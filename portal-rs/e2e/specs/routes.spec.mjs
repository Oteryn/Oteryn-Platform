import {test,expect} from '../fixtures.mjs';
import {routeRows as rows, routeCase} from '../matrix.mjs';
import {register,login,csrfRejected,pool,waitForWikiBudget} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {actor, listing} from '../game-sim-helpers.mjs';
import {query, seededAccount, seededStaff} from '../staff-rbac-helpers.mjs';
export const sample=(route,lang)=>route.replaceAll('{lang}',lang).replaceAll('{kind}',route.includes('stats/rankings')?'yesterday':route.includes('rankings')?'experience':'items').replaceAll('{tab}','experience').replaceAll('{slug}',route.startsWith('/admin/pages/')?'rules':'missing-e2e').replaceAll('{action}','approve').replace(/\{(?:floor|zoom|x|y)\}/g,'0').replace(/\{(?:name|slug|key|family|channel|filename|\*target|\*rest)\}/g,'missing-e2e').replace(/\{[^}]+\}/g,'019a541b-a000-7000-8000-000000000001');
// One test per route: let the shards split this file by test, not as one block.
test.describe.configure({mode:'parallel'});
let cookies,account,staffCookies;
test.beforeAll(async({browser},info)=>{
 const context=await browser.newContext({ignoreHTTPSErrors:true,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',locale:info.project.metadata.locale,viewport:info.project.use.viewport});
 const page=await context.newPage();account=await register(page,info.project.metadata.locale);await login(page,info.project.metadata.locale,account);cookies=await context.cookies();await context.close();
});
for(const row of rows)test(routeCase(row),async({page,context,browser},info)=>{
 const lang=info.project.metadata.locale;
 if(row.actor==='staff') {
   if (!staffCookies) {
     await seededStaff(page, lang, 'platform_admin');
     staffCookies = await context.cookies();
   } else {
     await context.addCookies(staffCookies);
   }
 } else if (row.actor === 'player') {
   await context.addCookies(cookies);
 } else {
   expect(row.actor).toBe('anonymous');
 }
 let target=sample(row.route,lang);
 if (row.route==='/admin/control/step-up' && row.method==='GET') {
   expect((await page.request.get(target)).status()).toBe(422);
   target+='?request_id=019a541b-a000-7000-8000-000000000001';
 }
 if (row.route==='/atlas/tiles/{version}/{floor}/{zoom}/{x}/{y}') {
   target=`/atlas/tiles/${'0'.repeat(40)}/7/1/0/0.webp`;
 }
 if (row.route.endsWith('/account/characters/{name}/profile') || row.route.includes('/collection/{character}')) {
   // Keep the ownership feed current with a portfolio on a separate fixture account;
   // a shard may run this file before any other spec publishes one.
   const owner = await seededAccount(lang);
   const [portfolio] = await query(
     "SELECT uuidv7() AS character_id, id AS world_id FROM world_status WHERE name='Local Bazaar World'",
   );
   expect(portfolio, 'the fixture world is present').toBeDefined();
   const publication = await fetch(`${process.env.PORTAL_E2E_GAME_CLOSURE_CONTROL_URL}/portfolio`, {
     method: 'POST',
     headers: {'content-type': 'application/json'},
     body: JSON.stringify({account_id: owner.id, ...portfolio}),
   });
   expect(publication.status, 'ownership fixture is published').toBe(200);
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
   if(new URL(m.location().url||'https://localhost/').pathname===expected&&m.text()===`Failed to load resource: the server responded with a status of ${row.status} (${({400:'Bad Request',401:'Unauthorized',403:'Forbidden',404:'Not Found',422:'Unprocessable Entity',503:'Service Unavailable'})[row.status]})`)return;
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
 expect(response.status(),`${target}: ${row.reason}`).toBe(row.status);
 if(row.status===503)expect(response.headers()['cache-control']).toContain('no-store');
 documentPath=new URL(response.url()).pathname;
 const text=await response.text();
 if(row.method==='GET'&&response.headers()['content-type']?.startsWith('text/html')&&/<html[\s>]/i.test(text)) {
   expect((await page.goto(target)).status()).toBe(row.status);
   expect(new URL(page.url()).pathname).toBe(documentPath);
   await assertShell(page,{status:row.status});
 }
 if(row.route==='/oauth/token') {
   const anonymousClient=await page.request.post(target,{form:{}});
   expect(anonymousClient.status()).toBe(401);
   expect((await anonymousClient.json()).error).toBe('invalid_client');
 }
 if(row.route==='/{lang}/account/journal/reports/email') {
   expect((await page.goto(`/${lang}/account/sudo`)).status()).toBe(200);
   const token=await page.locator('input[name=_csrf]').first().inputValue();
   const db=pool();
   try {
     const enabled=async()=>(await db.query('SELECT p.email_enabled FROM pd_report_preferences p JOIN accounts a ON a.id=p.account_id WHERE a.email=$1',[account.email])).rows[0]?.email_enabled;
     const revision=async()=>String((await db.query('SELECT pd_report_email_revision FROM accounts WHERE email=$1',[account.email])).rows[0].pd_report_email_revision);
     const update=fields=>page.request.post(target,{form:{_csrf:token,...fields},headers:{origin:'https://localhost:18443'},maxRedirects:0});
     const delivery=process.env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY==='smtp';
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
 }
 expect(errors).toEqual([]);
 await info.attach('route-coverage',{body:JSON.stringify({route:row.route,crate:row.crate,actor:row.actor,method:row.method,profile:process.env.PORTAL_E2E_MATRIX_PROFILE,status:response.status(),reason:row.reason}),contentType:'application/json'});
});
