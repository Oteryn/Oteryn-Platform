import {test,expect} from '../fixtures.mjs';
import fs from 'node:fs';
import {createECDH, randomBytes, randomUUID} from 'node:crypto';
import {register,login,csrfRejected,pool,waitForWikiBudget} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {formsFor, routeTitle} from '../qualification-coverage.mjs';
import {query, seededAccount, seededLogin, seededMfaAccount, seededStaff} from '../staff-rbac-helpers.mjs';
const rows=JSON.parse(fs.readFileSync(new URL('../route-expectations.json',import.meta.url),'utf8'));
export const sample=(route,lang)=>route.replaceAll('{lang}',lang).replaceAll('{kind}',route.includes('stats/rankings')?'yesterday':route.includes('rankings')?'experience':'items').replaceAll('{tab}','experience').replaceAll('{slug}',route.startsWith('/admin/pages/')?'rules':'missing-e2e').replaceAll('{action}','approve').replace(/\{(?:floor|zoom|x|y)\}/g,'0').replace(/\{(?:name|slug|key|family|channel|filename|\*target|\*rest)\}/g,'missing-e2e').replace(/\{[^}]+\}/g,'019a541b-a000-7000-8000-000000000001');
// One test per route: let the shards split this file by test, not as one block.
test.describe.configure({mode:'parallel'});
let cookies,account,staffCookies;
test.beforeAll(async({browser},info)=>{
 const context=await browser.newContext({ignoreHTTPSErrors:true,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',locale:info.project.metadata.locale,viewport:info.project.use.viewport});
 const page=await context.newPage();account=await register(page,info.project.metadata.locale);await login(page,info.project.metadata.locale,account);cookies=await context.cookies();await context.close();
});
for(const row of rows)test(routeTitle(row),async({page,context},info)=>{
 const lang=info.project.metadata.locale;
 const profile=row.profile || 'local';
 const origin=process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
 if(row.actor==='staff') {
   if (!staffCookies) {
     await seededStaff(page, lang, 'platform_admin');
     staffCookies = await context.cookies();
   } else {
     await context.addCookies(staffCookies);
   }
 }else if(row.actor==='player-mfa') {
   await seededLogin(page,lang,await seededMfaAccount(lang));
 }else if(row.actor==='player') await context.addCookies(cookies);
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
 if(row.method==='POST' && row.route.endsWith('/reports/notes')) {
   target+='?kind=session&id=019a541b-a000-7000-8000-000000000001';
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
 const fetchRoute = async (target, options) => {
   if(profile==='local') return page.request.fetch(target, options);
   const disabledOrigin=process.env.PORTAL_E2E_FEATURE_OFF_ORIGIN;
   expect(disabledOrigin, 'feature-off listener from local.mjs').toBeTruthy();
   const address=new URL(disabledOrigin);
   expect(address.origin).toBe('http://127.0.0.1:18081');
   await expect.poll(async()=>{
     try { return (await fetch(new URL('/healthz',address),{signal:AbortSignal.timeout(500)})).status; }
     catch { return 0; }
   }).toBe(200);
   const session=(await context.cookies(origin)).map(({name,value})=>`${name}=${value}`).join('; ');
   return page.request.fetch(new URL(target,address).href,{
     ...options,maxRedirects:0,headers:{...options.headers,cookie:session,host:new URL(origin).host},
   });
 };
 const headers={accept:row.actor==='player-mfa' ? 'application/json' : 'text/html',origin,'accept-language':lang};
 const response=await fetchRoute(target,{method:row.method,headers,
   ...(row.loginRedirect ? {maxRedirects:0} : {}),
   ...(row.method==='GET'?{}:row.json ? {data:{}} : {form:row.route==='/oauth/token'?{client_id:'e2e-local'}:{}}),
 });
 const weeklyPreference=row.route==='/{lang}/account/journal/reports/email';
 expect(response.status(),`${target}: ${row.reason}`).toBe(weeklyPreference?403:row.status);
 if(row.loginRedirect)expect(response.headers().location).toBe(`/${lang}/login`);
 if(row.status===503&&!weeklyPreference)expect(response.headers()['cache-control']).toContain('no-store');
 documentPath=new URL(response.url()).pathname;
 const text=await response.text();
 if(profile==='local'&&row.method==='GET'&&response.headers()['content-type']?.startsWith('text/html')&&/<html[\s>]/i.test(text)) {
   expect((await page.goto(target)).status()).toBe(row.status);
   expect(new URL(page.url()).pathname).toBe(documentPath);
   await assertShell(page,{status:row.status,coverage:{actor:row.actor,profile,forms:formsFor(row)}});
 }
 if(row.route==='/oauth/token') {
   const anonymousClient=await page.request.post(target,{form:{}});
   expect(anonymousClient.status()).toBe(401);
   expect((await anonymousClient.json()).error).toBe('invalid_client');
 }
 if (row.route==='/journal-reminders/worker.js' && profile==='local') {
   expect(response.headers()['content-type']).toContain('text/javascript');
   expect(response.headers()['cache-control']).toContain('no-store');
   expect(text).toContain('addEventListener');
 }
 if (row.route.endsWith('/journal/reminders') && profile==='local' && row.method==='POST') {
   const settings=await page.request.get(target);
   expect(settings.status()).toBe(200);
   const csrf=(await settings.text()).match(/data-csrf="([^"]+)"/)?.[1];
   expect(csrf).toBeTruthy();
   const key=createECDH('prime256v1');
   key.generateKeys();
   const endpoint=`https://fcm.googleapis.com/fcm/send/${randomUUID()}`;
   const data={endpoint,keys:{p256dh:key.getPublicKey().toString('base64url'),auth:randomBytes(16).toString('base64url')}};
   const send=(method,data)=>page.request.fetch(target,{method,headers:{...headers,'x-csrf-token':csrf},data});
   const subscription=()=>query('SELECT id FROM pd_journal_push_subscriptions WHERE endpoint=$1',[endpoint]);
   expect((await send('POST',{...data,expirationTime:1})).status()).toBe(400);
   expect(await subscription()).toEqual([]);
   try {
     expect((await send('POST',data)).status()).toBe(204);
     const saved=await subscription();
     expect(saved).toHaveLength(1);
     expect((await send('POST',data)).status()).toBe(204);
     expect(await subscription()).toEqual(saved);
   }finally{
     expect((await send('DELETE',{endpoint})).status()).toBe(204);
   }
   expect(await subscription()).toEqual([]);
 }
 if (profile==='feature-off' && row.method==='GET') {
   const nav = new Map([
     ['/{lang}/atlas/{floor}/{x}/{y}', 'atlas'],
     ['/{lang}/account/hunts/journal/{character}', 'account/hunts'],
     ['/{lang}/atlas/places/participation', 'atlas/places'],
   ]).get(row.route);
   if (nav) {
     const menu=await fetchRoute(`/${lang}/news`,{method:'GET',headers});
     expect(menu.status()).toBe(200);
     expect(await menu.text()).not.toContain(`href="/${lang}/${nav}"`);
   }
 }
 let status=response.status();
 if(weeklyPreference) {
   expect((await page.goto(`/${lang}/account/sudo`)).status()).toBe(200);
   const token=await page.locator('input[name=_csrf]').first().inputValue();
   const db=pool();
   try {
     const enabled=async()=>(await db.query('SELECT p.email_enabled FROM pd_report_preferences p JOIN accounts a ON a.id=p.account_id WHERE a.email=$1',[account.email])).rows[0]?.email_enabled;
     const update=fields=>fetchRoute(target,{method:'POST',form:{_csrf:token,...fields},headers,maxRedirects:0});
     expect(await enabled()).not.toBe(true);
     const optIn=await update({enabled:'true'});
     status=optIn.status();
     expect(status).toBe(row.status);
     if(profile==='feature-off') {
       expect(optIn.headers()['cache-control']).toContain('no-store');
       expect(await enabled()).not.toBe(true);
       const smtpUpdate=await page.request.post(target,{
         form:{_csrf:token,enabled:'true'},headers,maxRedirects:0,
       });
       expect(smtpUpdate.status()).toBe(204);
       expect(await enabled()).toBe(true);
       expect((await update({enabled:'true'})).status()).toBe(503);
       expect(await enabled()).toBe(true);
       expect((await update({})).status()).toBe(204);
       expect(await enabled()).toBe(false);
     }else{
       expect(await enabled()).toBe(true);
       await csrfRejected(page,target,{});
       expect(await enabled(),'missing token cannot change the stored preference').toBe(true);
       expect((await update({enabled:'FALSE'})).status()).toBe(422);
       expect(await enabled()).toBe(true);
       expect((await update({})).status()).toBe(204);
       expect(await enabled()).toBe(false);
     }
   }finally{await db.end();}
 }
 expect(errors).toEqual([]);
 await info.attach('route-coverage',{body:JSON.stringify({route:row.route,crate:row.crate,actor:row.actor,method:row.method,status,profile}),contentType:'application/json'});
});
