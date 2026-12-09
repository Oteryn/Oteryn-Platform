import {testWithIsolatedSource as test,expect} from '../fixtures.mjs';
import {loadInventory, navigationCase} from '../matrix.mjs';
import {isolatedClientSourceHeaders,register,login} from '../helpers.mjs';
import {sudo} from '../account-helpers.mjs';
import {assertShell} from '../shell.mjs';
const inventory=loadInventory();
let account,cookies;
test.beforeAll(async({browser},info)=>{
 const context=await browser.newContext({ignoreHTTPSErrors:true,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',locale:info.project.metadata.locale,viewport:info.project.use.viewport});
 const page=await context.newPage();account=await register(page,info.project.metadata.locale);await login(page,info.project.metadata.locale,account);cookies=await context.cookies();await context.close();
});
test.beforeEach(async({context})=>context.addCookies(cookies));
const unavailable=new Set(['online','rankings','guilds','houses','deaths','wiki','creatures','atlas','delivery','guild-stats','growth-rankings','reports','logins','pass','atlas-bestiary','wiki-places','account-dashboard']);
for(const section of inventory.sections) test(navigationCase(section),async({page},info)=>{
 const lang=info.project.metadata.locale;
 const path=section.path.startsWith('/')?section.path:`/${lang}/${section.path}`;
 if(['account-export','account-termination'].includes(section.section)) {
   // Password confirmation rotates its session. Keep the shared sweep session reusable.
   await page.context().clearCookies();
   await login(page,lang,account);
   await sudo(page,lang,account);
 }
 const errors=[];
 page.on('pageerror',e=>errors.push(e.message));
 page.on('console',m=>{if(m.type()==='error'&&!/^Failed to load resource: the server responded with a status of 503 \(Service Unavailable\)$/.test(m.text()))errors.push(m.text());});
 const response=await page.goto(path);
 expect(response.status(),path).toBe(unavailable.has(section.section)?503:200);
 const landed = new URL(page.url());
 if(response.status()===503)expect(response.headers()['cache-control']).toContain('no-store');
 await assertShell(page);
 const destination = `a[href="${path}"]:not([hreflang])`;
 const currentLinks = page.locator(`header ${destination}, #podglad-konta ${destination}, footer.foot ${destination}`);
 if (section.section === 'account-remembered-devices') {
   expect(landed.pathname + landed.hash).toBe(path);
   await expect(page.locator('main h2#remembered-devices')).toBeVisible();
   const mfa = `a[href="/${lang}/mfa"][aria-current="page"]`;
   await expect(page.locator(`header ${mfa}, #podglad-konta ${mfa}, footer.foot ${mfa}`).first()).toBeAttached();
   expect(await currentLinks.count()).toBeGreaterThan(0);
 } else if (section.section === 'account-export-confirmation') {
   expect(landed.pathname + landed.search).toBe(`/${lang}/account/sudo?return_to=export`);
   await expect(page.locator(`main a[href="${path}"]`)).toBeVisible();
   expect(await currentLinks.count()).toBeGreaterThan(0);
 } else if (section.section === 'atlas-bestiary') {
   expect(landed.pathname).toBe(path);
   await expect(currentLinks).toHaveCount(0);
   await expect(page.locator(`header a[href="/${lang}/atlas"][aria-current="page"]`)).toHaveCount(1);
 } else if (section.section === 'wiki-places') {
   // The local profile has no qualified Places source. The route stays
   // addressable, and the published Wiki parent is the active destination.
   await expect(currentLinks).toHaveCount(0);
   await expect(page.locator(`header a[href="/${lang}/wiki"][aria-current="page"]`)).toHaveCount(1);
 } else {
   expect(await currentLinks.count(), `published destination ${path}`).toBeGreaterThan(0);
   const labels = await currentLinks.allTextContents();
   expect(labels.every(text => text.trim().length > 0), 'each route has a readable label').toBe(true);
   const states = await currentLinks.evaluateAll(links => links.map(link => link.getAttribute('aria-current')));
   expect(states, 'an active link identifies the current route').toContain('page');
 }
 expect(errors).toEqual([]);
 await info.attach('navigation-coverage', {body: JSON.stringify({
   section: section.section, actor: 'player', profile: process.env.PORTAL_E2E_MATRIX_PROFILE,
 }), contentType: 'application/json'});
});

test('module navigation opens every enabled group by keyboard and touch', { tag: '@layout' }, async ({page, browser}, info) => {
 const lang = info.project.metadata.locale;
 const url = `/${lang}/news`;
 await page.goto(url);
 const menu = page.locator('#portal-header details.om-fallback-menu');
 const summary = menu.locator(':scope > summary');
 const nav = page.locator('#portal-navigation');
 const mobile = info.project.use.viewport.width <= 960;
 if (mobile) {
   await expect(nav).toBeHidden();
   await summary.focus();
   await page.keyboard.press('Enter');
 } else {
   await expect(summary).toBeHidden();
 }
 await expect(nav).toBeVisible();
 const panels = nav.locator('.om-panel');
 await expect(panels).toHaveCount(2);
 for (const panel of await panels.all()) {
   await panel.locator('..').locator('summary').focus();
   await page.keyboard.press('Enter');
   await expect(panel.locator('a').first()).toBeVisible();
   const bounds = await panel.boundingBox();
   expect(bounds.x).toBeGreaterThanOrEqual(0);
   expect(bounds.x + bounds.width).toBeLessThanOrEqual(info.project.use.viewport.width);
 }
 const context = await browser.newContext({extraHTTPHeaders:isolatedClientSourceHeaders(),ignoreHTTPSErrors:true, hasTouch:true, viewport:info.project.use.viewport, locale:lang, baseURL:process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443'});
 try {
   await context.addCookies(cookies);
   const screen = await context.newPage();
   for (const id of await panels.evaluateAll(nodes => nodes.map(node => node.id))) {
     await screen.goto(url);
     if (mobile) await screen.locator('.om-fallback-menu > summary').tap();
     await screen.locator('#' + id).locator('..').locator('summary').tap();
     const link = screen.locator('#' + id).locator('a').last();
     const destination = await link.getAttribute('href');
     await link.tap();
     await expect(screen).toHaveURL(new URL(destination, screen.url()).href);
   }
 } finally {
   await context.close();
 }
});

test('module navigation remains usable when the world route disallows scripts', { tag: '@layout' }, async ({page}, info) => {
 const lang = info.project.metadata.locale;
 const response = await page.goto(`/${lang}/worlds`);
 expect(response.headers()['content-security-policy']).toContain("default-src 'none'");
 await expect(page.locator('script[src$="/thais/home.js"]')).toHaveCount(0);
 const menu = page.locator('details.om-fallback-menu');
 const summary = menu.locator(':scope > summary');
 const nav = page.locator('#portal-navigation');
 if (info.project.use.viewport.width <= 960) await summary.click();
 await expect(nav).toBeVisible();
 await nav.locator('.om-section > summary').first().click();
 const wiki = nav.locator(`a[href="/${lang}/wiki"]`);
 await expect(wiki).toBeVisible();
 await wiki.click();
 await expect(page).toHaveURL(new URL(`/${lang}/wiki`, page.url()).href);
});
