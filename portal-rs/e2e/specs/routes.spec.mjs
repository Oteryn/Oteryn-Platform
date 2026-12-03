import {test,expect} from '../fixtures.mjs';
import fs from 'node:fs';
import {register,login,csrfRejected,pool,waitForWikiBudget} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {query, seededAccount, seededStaff} from '../staff-rbac-helpers.mjs';
const rows=JSON.parse(fs.readFileSync(new URL('../route-expectations.json',import.meta.url),'utf8'));
export const sample=(route,lang)=>route.replaceAll('{lang}',lang).replaceAll('{kind}',route.includes('stats/rankings')?'yesterday':route.includes('rankings')?'experience':'items').replaceAll('{tab}','experience').replaceAll('{slug}',route.startsWith('/admin/pages/')?'rules':'missing-e2e').replaceAll('{action}','approve').replace(/\{(?:floor|zoom|x|y)\}/g,'0').replace(/\{(?:name|slug|key|family|channel|filename|\*target|\*rest)\}/g,'missing-e2e').replace(/\{[^}]+\}/g,'019a541b-a000-7000-8000-000000000001');
// One test per route: let the shards split this file by test, not as one block.
test.describe.configure({mode:'parallel'});
const seen = new Set();
for (const row of rows) {
  const title = row.case ?? `route ${row.crate} ${row.route}`;
  if (seen.has(title)) throw new Error('Duplicate route expectation: ' + title);
  seen.add(title);
  test(title, async ({browser, browserDiagnostics}, info) => {
    const {additionalChecks, ...expected} = row;
    for (const check of [expected, ...(additionalChecks ?? [])]) {
      await test.step(`${check.method} as ${check.actor}`, async () => {
        const context = await browser.newContext({
          baseURL: process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443',
          locale: info.project.metadata.locale,
          viewport: info.project.use.viewport,
          ignoreHTTPSErrors: true,
        });
        browserDiagnostics(context);
        try {
          await verify({crate: row.crate, route: row.route, ...check}, await context.newPage(), info);
        } finally {
          await context.close();
        }
      });
    }
  });
}

async function verify(row, page, info) {
 const lang=info.project.metadata.locale;
 const gmRoute=row.actor==='game_master_senior';
 const account=row.actor==='staff'||gmRoute
   ? await seededStaff(page, lang, gmRoute ? row.actor : 'platform_admin')
   : await register(page,lang);
 if(row.actor!=='staff'&&!gmRoute) await login(page,lang,account);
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
   await assertShell(page,{status:expectedStatus});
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
     const update=fields=>page.request.post(target,{form:{_csrf:token,...fields},headers:{origin:'https://localhost:18443'},maxRedirects:0});
     expect((await update({enabled:'true'})).status()).toBe(503);
     expect(await enabled()).toBeUndefined();
     await db.query('INSERT INTO pd_report_preferences(account_id,email_enabled) SELECT id,true FROM accounts WHERE email=$1',[account.email]);
     await csrfRejected(page,target,{});
     expect(await enabled(),'missing token cannot change the stored preference').toBe(true);
     expect((await update({})).status()).toBe(204);
     expect(await enabled()).toBe(false);
   }finally{await db.end();}
 }
 expect(errors).toEqual([]);
 await info.attach('route-coverage',{body:JSON.stringify({route:row.route,crate:row.crate,actor:row.actor,method:row.method,status:response.status(),reason:row.reason}),contentType:'application/json'});
}
