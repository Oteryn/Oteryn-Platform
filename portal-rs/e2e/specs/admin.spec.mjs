import {test,expect} from '../fixtures.mjs';
import {register,login,submit,csrfRejected,pool} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {confirmStaffPassword,isolatedAdmin,isolatedSeededAdmin,role} from '../staff-rbac-helpers.mjs';
import * as OTPAuth from 'otpauth';

test('staff bootstrap and mandatory MFA',{ tag: '@layout' }, async({page},info)=>{
 test.setTimeout(150_000);
 const lang=info.project.metadata.locale;
 const staff=await register(page,lang);
 const db=pool();
 try{
   // Same first-staff SQL bootstrap used by the owning admin crate's tests.
   await db.query("INSERT INTO account_roles(account_id,role_id) SELECT a.id,r.id FROM accounts a CROSS JOIN roles r WHERE a.email=$1 AND r.key='platform_admin'",[staff.email]);
 }finally{await db.end();}
 await login(page,lang,staff);
 expect((await page.goto(`/admin?lang=${lang}`)).status()).toBe(403);
 const saved=lang==='pl'?'en':'pl';
 expect((await page.goto(`/language/${saved}`)).status()).toBe(200);
 expect((await page.goto('/admin')).status()).toBe(403);
 await expect(page.locator('html')).toHaveAttribute('lang',saved);
 await expect(page.locator('main h1')).toHaveText(saved==='pl'?'Wymagane uwierzytelnianie wieloskładnikowe':'Multi-factor authentication required');
 expect((await page.goto(`/language/${lang}`)).status()).toBe(200);
 await page.goto(`/${lang}/mfa`);
 await submit(page,'main form[action$="/mfa/enroll"]',{password:staff.password});
 const secret=await page.locator('main .op-prose').innerText();
 staff.totpSecret = secret.trim();
 const totp=new OTPAuth.TOTP({secret:staff.totpSecret,algorithm:'SHA1',digits:6,period:30});
 await submit(page,'main form[action$="/mfa/confirm"]',{password:staff.password,code:totp.generate()});
 const recoveryFields=page.locator('main textarea[readonly]');
 await expect(recoveryFields.first()).toBeVisible({timeout:30_000});
 const codes=await recoveryFields.allTextContents();
 expect(codes.length).toBeGreaterThan(0);
 await login(page,lang,staff);
 await expect(page).toHaveURL(/mfa\/challenge/);
 await submit(page,'main form[action$="/mfa/challenge"]',{code:codes[0]});
 await confirmStaffPassword(page,lang,staff);
 const response=await page.goto(`/admin?lang=${lang}`);
 expect(response.status()).toBe(200);
 expect(new URL(response.url()).pathname).toBe('/admin');
 await test.step('the populated audit table fits the viewport', async () => {
   await role(page, 'admin.access audit.view');
   expect((await page.goto(`/admin/console/audit?lang=${lang}`)).status()).toBe(200);
   const table = page.locator('main .op-table-wrap').first();
   await expect(table).toBeVisible();
   if (info.project.use.viewport.width === 390) {
     expect(await table.evaluate(element => element.scrollWidth > element.clientWidth)).toBe(true);
   }
 });
 expect((await page.goto(`/admin?lang=${lang}`)).status()).toBe(200);
});

async function sweep(page,info,lang,part){
 const linked=await page.locator('nav a[href]').evaluateAll(nodes=>nodes.map(n=>n.getAttribute('href')).filter(h=>/^\/(?:pl\/|en\/)?admin(?:\/|$)|^\/console(?:\/|$)/.test(h)));
 // The step-up form is rendered only for a syntactically valid request ID.
 const stepUp='/admin/control/step-up?request_id=019b0760-3bc0-7000-8000-000000000001';
 const media = `/admin/media?lang=${lang}`;
 const paths = [...new Set([
   ...linked.map(path => path === '/admin/media' ? media : path),
   '/admin/players', '/admin/roles', `/admin/console/audit?lang=${lang}`,
   '/admin/news', '/admin/pages', '/admin/events', media, '/admin/wiki',
   '/admin/world', '/admin/commerce', '/admin/support/tickets', `/${lang}/admin/support/tickets`,
   '/admin/moderation/reports', '/admin/moderation/enforcement', `/admin/${lang}/bazaar`,
   stepUp, `/console/dashboard?lang=${lang}`, `/admin/console/access?lang=${lang}`,
   `/admin/console/players?lang=${lang}`, `/admin/console/approvals?lang=${lang}`,
 ])];
 // The Game dashboard refuses platform-only staff with a localized shell.
 const refused=new Set([`/console/dashboard?lang=${lang}`]);
 const failures=[];
 const staffContext=page.context();
 const attempted=[];
 // Each worker checks one destination and issues one link probe at a time.
 const pageWorkers=3;
 const sweeps=await Promise.allSettled(Array.from({length:pageWorkers},async(_,offset)=>{
   const screen=await staffContext.newPage();
   try {
     for(let i=offset;i<paths.length;i+=pageWorkers) {
       const path=paths[i];
       attempted.push(path);
       try {
         await test.step(path,async()=>{
           const response=await screen.goto(path);
           const status=response.status();
           if(status===(refused.has(path)?403:200)) {
             // The announcements editor follows the staff language.
             const announcements = path === '/admin/announcements';
             if(await screen.locator('html').getAttribute('lang')!==lang) failures.push(`${path}: wrong page language`);
             if (announcements) {
               await expect(screen.getByRole('heading', {level: 1})).toHaveText(lang === 'pl' ? 'Ogłoszenia' : 'Announcements');
             }
             // assertShell also checks CSRF on every POST form.
             await assertShell(screen,{status,isolateLanguageProbes:true});
           } else {
             failures.push(`${path}: HTTP ${status}`);
             const forms=await screen.locator('form[method=post i]').evaluateAll(forms=>forms.map(f=>({action:f.getAttribute('action')||location.pathname,fields:Object.fromEntries(new FormData(f))})));
             for(const form of forms) await csrfRejected(screen,form.action,form.fields);
           }
         });
       } catch(error) {
         failures.push(`${path}: ${error.message}`);
       }
     }
   } finally {
     await screen.close();
   }
 }));
 for(const [index,result] of sweeps.entries()) {
   if(result.status==='rejected') failures.push(`worker ${index+1}: ${result.reason.message}`);
 }
 await info.attach('admin-findings',{body:JSON.stringify({paths,attempted,failures},null,2),contentType:'application/json'});
 expect.soft(attempted.toSorted()).toEqual(paths.toSorted());
 expect.soft(failures).toEqual([]);
 // Opening navigation must not grant Game read permission to the bootstrap role.
}
for(const part of [0,1]) {
 test(`staff navigation sweep ${part+1}`,async({browser},info)=>{
  test.setTimeout(240_000);
  const lang=info.project.metadata.locale;
  const {context,page}=await isolatedSeededAdmin(browser,info);
  try {
   expect((await page.goto(`/admin?lang=${lang}`)).status()).toBe(200);
   await sweep(page,info,lang,part);
  } finally {
   await context.close();
  }
 });
}

test('GM console refuses platform-only staff',async({browser},info)=>{
 const lang=info.project.metadata.locale;
 const {context:staffContext,page}=await isolatedSeededAdmin(browser,info);
 expect((await page.request.get('/admin/console/players?q=Local')).status()).toBe(403);
 expect((await page.request.get('/console/dashboard?agent=unavailable')).status()).toBe(403);
 await test.step('Game dashboard refuses platform-only staff with a localized shell',async()=>{
   const response = await page.goto(`/console/dashboard?lang=${lang}`);
   expect(response.status()).toBe(403);
   expect(new URL(response.url()).pathname).toBe('/console/dashboard');
   await expect(page.locator('html')).toHaveAttribute('lang',lang);
   await assertShell(page,{status:403});
 });
 await staffContext.close();
});

test('privileged role grants and non-staff admin access are refused',async({browser},info)=>{
 test.setTimeout(150_000);
 const lang=info.project.metadata.locale;
 const {context:staffContext,page,account:staff}=await isolatedAdmin(browser,info);
 const context=await browser.newContext({ignoreHTTPSErrors:true,viewport:info.project.use.viewport,locale:info.project.metadata.locale,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443'});
 const ordinary=await context.newPage();const account=await register(ordinary,lang);await login(ordinary,lang,account);
 await test.step('four-eyes boundary: an MFA staff member cannot grant a privileged role alone',async()=>{
   const db=pool();
   try {
     const target=(await db.query('SELECT id FROM accounts WHERE email=$1',[account.email])).rows[0].id;
     const role=(await db.query("SELECT id FROM roles WHERE key='platform_admin'")).rows[0].id;
     const token=await page.locator('input[name=_csrf]').first().inputValue();
     const fields={account:target,role,action:'grant',reason:'role_assignment'};
     await csrfRejected(page,'/admin/roles',fields);
     const denials=async()=>Number((await db.query("SELECT count(*) AS n FROM audit_log WHERE actor=(SELECT id FROM accounts WHERE email=$1) AND action='admin.access.denied' AND target='/admin/roles'",[staff.email])).rows[0].n);
     const before=await denials();
     const refused=await page.request.post('/admin/roles',{form:{...fields,_csrf:token},headers:{origin:new URL(page.url()).origin},maxRedirects:0});
     expect(refused.status()).toBe(403);
     expect(Number((await db.query('SELECT count(*) AS n FROM account_roles WHERE account_id=$1 AND role_id=$2',[target,role])).rows[0].n)).toBe(0);
     expect(await denials()).toBe(before+1);
   }finally{await db.end();}
 });
 expect((await ordinary.goto('/admin')).status()).toBe(403);
 for(const path of ['/admin/support/tickets','/admin/moderation/reports','/admin/moderation/enforcement','/admin/control/step-up','/console/dashboard','/admin/console/players']) expect((await ordinary.goto(path)).status(),path).toBe(403);
 await staffContext.close();
 await context.close();
});
