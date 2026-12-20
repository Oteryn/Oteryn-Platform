import {testWithIsolatedSource as test,expect} from '../fixtures.mjs';
import {routeRows as rows, routeCase} from '../matrix.mjs';
import {login,csrfRejected,exportOptions,pool,waitForWikiBudget} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {requestSource} from '../gameapi-helpers.mjs';
import {actor, listing, publishFixturePortfolio} from '../game-sim-helpers.mjs';
import {query, seededAccount, seededStaff, seededSudo} from '../staff-rbac-helpers.mjs';
import {weeklyEmailDelivery, weeklyEmailTest} from '../standalone.mjs';
const weeklyEmailRoute = '/{lang}/account/journal/reports/email';
export const sample = (route, lang) => route
 .replace(/^\/\{code\}(?=\/)/, `/${lang}`)
 .replaceAll('{lang}', lang)
 .replace('/static/status/{asset}', '/static/status/status.css')
 .replace('/download/{platform}', '/download/linux')
 .replaceAll('{kind}', route.includes('stats/rankings') ? 'yesterday' : route.includes('rankings') ? 'experience' : 'items')
 .replaceAll('{tab}', 'experience')
 .replaceAll('{slug}', route.startsWith('/admin/pages/') ? 'rules' : 'missing-e2e')
 .replaceAll('{action}', 'approve')
 .replace(/\{(?:floor|zoom|x|y)\}/g, '0')
 .replace(/\{(?:name|slug|key|family|channel|filename|\*target|\*rest)\}/g, 'missing-e2e')
 .replace(/\{[^}]+\}/g, '019a541b-a000-7000-8000-000000000001');
// One test per route: let the shards split this file by test, not as one block.
test.describe.configure({mode:'parallel'});
const seen = new Set();
for (const row of rows.filter(row => !row.spec)) {
 const title = routeCase(row);
 if (seen.has(title)) throw new Error('Duplicate route expectation: ' + title);
 seen.add(title);
 const annotation = row.route === weeklyEmailRoute ? [{type: weeklyEmailTest}] : [];
 test(title, {annotation}, async ({page, browser}, info) => verify(row, page, browser, info));
}

async function verify(row, page, browser, info) {
 const weeklyDelivery = row.route === weeklyEmailRoute ? weeklyEmailDelivery() : undefined;
 const lang=info.project.metadata.locale;
 if (row.route === '/oauth/authorize' || row.route === '/oauth/token') {
   // OAuth and sign-in share a source budget. Reserve a source per OAuth route and project.
   await page.context().setExtraHTTPHeaders(requestSource(info, row.route === '/oauth/authorize' ? 15 : 16));
 }
 const gmRoute=row.actor==='game_master_senior';
 const playerRoute=row.actor==='player'||row.actor==='owner';
 const account=row.actor==='staff'||gmRoute
   ? await seededStaff(page, lang, gmRoute ? row.actor : 'platform_admin')
   : playerRoute ? await seededAccount(lang) : undefined;
 if(playerRoute) await login(page,lang,account);
 const disabled=row.disabled && process.env[row.disabled.flag]==='false';
 const expectedStatus=disabled ? row.disabled.status : row.status;
 let target=sample(row.route,lang)+(gmRoute?`?lang=${lang}`:'');
 if (row.crate === 'wiki' && row.method === 'GET' && expectedStatus === 503
     && ['/wiki', '/{lang}/wiki'].includes(row.route)) {
   // Select the Game catalogue explicitly. Published editorial guides can
   // keep the mixed index available while its catalogue is cold.
   target += '?kind=items';
 }
 const redirect = disabled ? undefined : row.redirect;

 if (row.route==='/admin/control/step-up' && row.method==='GET') {
   expect((await page.request.get(target)).status()).toBe(422);
   target+='?request_id=019a541b-a000-7000-8000-000000000001';
 }
 if (row.route==='/atlas/tiles/{version}/{floor}/{zoom}/{x}/{y}') {
   target=`/atlas/tiles/${'0'.repeat(40)}/7/1/0/0.webp`;
 }
 if (row.method === 'GET' && row.route.includes('/collection/{character}')) {
   // The tested account needs a current roster to prove the sampled ID is absent.
   await publishFixturePortfolio(account.id);
 }
 if (row.route.endsWith('/account/characters/{name}/profile')) {
   // Keep the ownership feed current with a portfolio on a separate fixture account;
   // a shard may run this file before any other spec publishes one.
   const owner = await seededAccount(lang);
   await publishFixturePortfolio(owner.id);
 }
 if (row.route==='/{lang}/account/bazaar/{listing}/report') {
   // The moderation route accepts reports on visible active listings from non-owners.
   expect((await page.request.get(target)).status()).toBe(404);
   const [buyer] = await query('SELECT id FROM accounts WHERE email=$1', [account.email]);
   const seller = await actor(browser, info, {mfa: true});
   try {
     const active = await listing(seller, buyer, lang);
     target = `/${lang}/account/bazaar/${active.id}/report`;
   } finally {
     await seller.context.close();
   }
 }
 const errors=[];
 let documentPath=new URL(target,'https://localhost:18443').pathname;
 page.on('pageerror',e=>errors.push(e.message));
 page.on('console',m=>{
   if(m.type()!=='error')return;
   const expected=documentPath;
   if(new URL(m.location().url||'https://localhost/').pathname===expected&&m.text()===`Failed to load resource: the server responded with a status of ${expectedStatus} (${({400:'Bad Request',401:'Unauthorized',403:'Forbidden',404:'Not Found',422:'Unprocessable Entity',503:'Service Unavailable'})[expectedStatus]})`)return;
   errors.push(m.text());
 });
 if (row.method === 'GET') await waitForWikiBudget(target, 2);
 if (row.route.endsWith('/verify-email')) {
   // Reserve capacity for the request, browser navigation and language-link check.
   await expect.poll(async () => {
     const [budget] = await query(
       "SELECT COALESCE(max(count),0) AS used FROM web_rate_limits WHERE limiter_name='identity-verification-source' AND window_start=date_trunc('minute',clock_timestamp())",
     );
     return Number(budget.used);
   }, {timeout: 65_000, intervals: [1000]}).toBeLessThanOrEqual(7);
 }
 const response=await page.request.fetch(target,{method:row.method,headers:{accept:'text/html',origin:'https://localhost:18443','accept-language':lang},...(row.method==='GET'?{}:{form:row.route==='/oauth/token'?{client_id:'e2e-local'}:{}})});
 expect(response.status(),`${target}: ${row.reason}`).toBe(expectedStatus);
 if(row.method==='HEAD')expect((await response.body()).length).toBe(0);
 if(expectedStatus===503)expect(response.headers()['cache-control']).toContain('no-store');
 documentPath=new URL(response.url()).pathname;
 if (row.method === 'GET' && (row.exactPath || (row.actor === 'staff' || gmRoute))) {
   expect(documentPath, 'terminal route').toBe(new URL(redirect ? sample(redirect, lang) : target, response.url()).pathname);
 }
 const text=await response.text();
 if(row.method==='GET'&&response.headers()['content-type']?.startsWith('text/html')&&/<html[\s>]/i.test(text)) {
   expect((await page.goto(target)).status()).toBe(expectedStatus);
   if (row.route === '/{lang}/account/privacy/export') {
     expect(new URL(page.url()).pathname).toBe('/'+lang+'/account/sudo');
     expect(new URL(page.url()).searchParams.get('return_to')).toBe('export');
   }
   expect(new URL(page.url()).pathname).toBe(documentPath);
   if (expectedStatus === 404 && row.route.endsWith('/services')) {
     await expect(page.locator('main h1')).toHaveText(lang === 'pl' ? 'Nie znaleziono strony' : 'Page not found');
     await expect(page.locator('main form')).toHaveCount(0);
   }
   await assertShell(page,{status:expectedStatus});
 }
 if(row.route==='/oauth/token') {
   const anonymousClient=await page.request.post(target,{form:{}});
   expect(anonymousClient.status()).toBe(401);
   expect((await anonymousClient.json()).error).toBe('invalid_client');
 }
 if(row.route===weeklyEmailRoute) {
   expect((await page.goto(`/${lang}/account/sudo`)).status()).toBe(200);
   const token=await page.locator('input[name=_csrf]').first().inputValue();
   const db=pool();
   try {
     const enabled=async()=>(await db.query('SELECT p.email_enabled FROM pd_report_preferences p JOIN accounts a ON a.id=p.account_id WHERE a.email=$1',[account.email])).rows[0]?.email_enabled;
     const revision=async()=>String((await db.query('SELECT pd_report_email_revision FROM accounts WHERE email=$1',[account.email])).rows[0].pd_report_email_revision);
     const update=fields=>page.request.post(target,{form:{_csrf:token,...fields},headers:{origin:'https://localhost:18443'},maxRedirects:0});
     const delivery=weeklyDelivery==='smtp';
     expect((await update({enabled:'false',revision:await revision()})).status()).toBe(422);
     expect(await enabled(),'invalid input cannot change the stored preference').toBe(undefined);
     const subscribe={enabled:'true',revision:await revision()};
     expect((await update(subscribe)).status()).toBe(delivery?204:503);
     expect(await enabled()).toBe(delivery?true:undefined);
     await csrfRejected(page,target,{revision:await revision()});
     expect(await enabled(),'missing token cannot change the stored preference').toBe(delivery?true:undefined);
     expect((await update({revision:await revision()})).status()).toBe(204);
     expect(await enabled()).toBe(false);
     expect((await update(subscribe)).status()).toBe(delivery?409:503);
     expect(await enabled()).toBe(false);
   }finally{await db.end();}
   await seededSudo(page,lang,account);
   const exported=await page.request.post(`/${lang}/account/privacy/export`,await exportOptions(page,lang));
   expect(exported.status()).toBe(200);
   const data=await exported.json();
   expect(data.account.id).toBe(account.id);
   expect(data.pd_report_preferences).toEqual([expect.objectContaining({email_enabled:false})]);
 }
 expect(errors).toEqual([]);
 await info.attach('route-coverage',{body:JSON.stringify({route:row.route,crate:row.crate,actor:row.actor,method:row.method,profile:process.env.PORTAL_E2E_MATRIX_PROFILE,status:response.status(),reason:row.reason}),contentType:'application/json'});
}
