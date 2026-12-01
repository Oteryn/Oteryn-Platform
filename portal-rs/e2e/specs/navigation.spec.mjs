import {test,expect} from '../fixtures.mjs';
import fs from 'node:fs';
import {register,login} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {sectionTitle} from '../qualification-coverage.mjs';
const inventory=JSON.parse(fs.readFileSync(new URL('../inventory.json',import.meta.url),'utf8'));
let cookies;
test.beforeAll(async({browser},info)=>{
 const context=await browser.newContext({ignoreHTTPSErrors:true,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',locale:info.project.metadata.locale,viewport:info.project.use.viewport});
 const page=await context.newPage();const account=await register(page,info.project.metadata.locale);await login(page,info.project.metadata.locale,account);cookies=await context.cookies();await context.close();
});
test.beforeEach(async({context})=>context.addCookies(cookies));
const unavailable=new Set(['online','rankings','guilds','houses','deaths','wiki','creatures','atlas','delivery','guild-stats','growth-rankings','reports','logins','pass','atlas-bestiary','account-dashboard','wiki-places']);
for(const section of inventory.sections) test(sectionTitle(section),async({page},info)=>{
 const lang=info.project.metadata.locale;
 const path=section.path.startsWith('/')?section.path:`/${lang}/${section.path}`;
 const errors=[];
 page.on('pageerror',e=>errors.push(e.message));
 page.on('console',m=>{if(m.type()==='error'&&!(section.section==='account-export-confirmation'&&new URL(m.location().url).pathname===`/${lang}/account/privacy/export`&&m.text().includes('403 (Forbidden)'))&&!/^Failed to load resource: the server responded with a status of 503 \(Service Unavailable\)$/.test(m.text()))errors.push(m.text());});
 // Query/fragment links share a path with another section. Their link is
 // checked separately from the canonical current-page state.
 const target = new URL(path, process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443');
 const href = `header a[href="${path}"], #podglad-konta a[href="${path}"], footer.foot a[href="${path}"]`;
 const sandboxWithoutPackage = section.section === 'sandbox-coin-checkout'
   && !process.env.PORTAL_COIN_PACKAGES;
 if (sandboxWithoutPackage) {
   await page.goto(`/${lang}/panel/payments`);
   await expect(page.locator(href)).toHaveCount(0);
   await expect(page.locator(`main a[href="${path}"]`)).toHaveCount(0);
 }
 if (section.section.startsWith('account-export') || target.hash) {
   await page.goto(`/${lang}/news`);
   await expect(page.locator(href).first()).toBeAttached();
 }
 const response=await page.goto(path);
 const status = section.section === 'account-export-confirmation' ? 403 : (sandboxWithoutPackage || unavailable.has(section.section)) ? 503 : 200;
 expect(response.status(),path).toBe(status);
 if(status===503)expect(response.headers()['cache-control']).toContain('no-store');
 if (section.section === 'account-export') {
   expect(new URL(page.url()).pathname).toBe(`/${lang}/account/sudo`);
 } else if (section.section === 'account-export-confirmation') {
   // The canonical confirmation page requires recent sudo.
   expect(new URL(page.url()).pathname).toBe(target.pathname);
 } else if (!sandboxWithoutPackage) {
   await assertShell(page,{status});
   const links = page.locator(href);
   expect(await links.count(), `published destination ${path}`).toBeGreaterThan(0);
   const labels = await links.allTextContents();
   expect(labels.every(text => text.trim().length > 0), 'each route has a readable label').toBe(true);
   if (target.hash) {
     await expect(page.locator(target.hash)).toHaveCount(1);
   } else {
     const states = await links.evaluateAll(nodes => nodes.map(link => link.getAttribute('aria-current')));
     expect(states, 'an active link identifies the current route').toContain('page');
   }
 }
 await info.attach('registry-coverage',{body:JSON.stringify({
   section:section.section,path:section.path,actor:'player',profile:'local',
 }),contentType:'application/json'});
 expect(errors).toEqual([]);
});

test('module navigation opens every enabled group by keyboard and touch', async ({page, browser}, info) => {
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
 const context = await browser.newContext({ignoreHTTPSErrors:true, hasTouch:true, viewport:info.project.use.viewport, locale:lang, baseURL:process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443'});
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

test('module navigation remains usable when the world route disallows scripts', async ({page}, info) => {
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
