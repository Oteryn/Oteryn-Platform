import {expect} from '@playwright/test';
import * as OTPAuth from 'otpauth';
import fs from 'node:fs';
import path from 'node:path';
import {spawnSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import crypto from 'node:crypto';
import {pool,csrfRejected,submit,register,login,password,waitForLoginBudget} from './helpers.mjs';
export const unique=()=>`staff_rbac_${crypto.randomBytes(10).toString('hex')}`;
// admin.spec writes this state; a shard without it signs in a seeded staff account instead.
export async function staffState(browser,info){
 const file=path.join(process.env.PORTAL_E2E_AUTH_DIRECTORY,`staff-${info.project.name}.json`);
 if(fs.existsSync(file))return file;
 const lang=info.project.metadata.locale;
 const account=await seededMfaAccount(lang);
 await query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",[account.id]);
 const context=await browser.newContext({baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',ignoreHTTPSErrors:true,locale:lang});
 try{
  await seededLogin(await context.newPage(),lang,account);
  fs.writeFileSync(file,JSON.stringify(await context.storageState()),{mode:0o600});
 }finally{await context.close();}
 return file;
}
export async function staff(browser,info){const context=await browser.newContext({storageState:await staffState(browser,info),baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',ignoreHTTPSErrors:true,locale:info.project.metadata.locale});return {context,page:await context.newPage()};}
export async function query(sql,args=[],databaseURL){const db=pool(databaseURL);try{return (await db.query(sql,args)).rows;}finally{await db.end();}}
export async function player(page,lang){const account=await register(page,lang);await login(page,lang,account);return {...account,id:(await query('SELECT id FROM accounts WHERE email=$1',[account.email]))[0].id};}

export async function seedAccount(lang, role) {
  const { id: accountId, email, password } = await seededAccount(lang);
  const credentials = { email, password };
  if (!role) return { credentials, accountId };
  const { recoveryCodes } = await seed('account-mfa', { accountId, password });
  expect(recoveryCodes).toHaveLength(8);
  const grants = await query(
    'INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2 AND built_in RETURNING role_id',
    [accountId, role],
  );
  expect(grants).toHaveLength(1);
  return { credentials, accountId, recoveryCodes };
}

// roles.html has select controls and named submit buttons; submit() cannot fill selects.
// support_web.rs renders hidden action controls and select controls in SSR forms.
export async function action(page,selector,values={},button){const form=page.locator(selector).first();const url=await form.getAttribute('action');const fields=await form.evaluate(f=>Object.fromEntries(new FormData(f)));await csrfRejected(page,url,{...fields,...values});for(const [name,value] of Object.entries(values)){const field=form.locator(`[name="${name}"]`);if(await field.evaluate(e=>e.tagName)==='SELECT')await field.selectOption(value);else await field.fill(value);}await form.locator(button?`button[value="${button}"]`:'button').first().click();}
export async function role(page,permissions=''){const key=unique();await page.goto('/admin/roles');await action(page,'form:has(input[name=key])',{key,permissions,reason:'role_assignment'},'create');const id=(await query('SELECT id FROM roles WHERE key=$1',[key]))[0].id;await rolePage(page,id);await expect(page.locator('main'),'created role is visible').toContainText(key);return id;}
export async function membership(page,account,role,op,connect=pool){await rolePage(page,role);await action(page,'form:has(input[name=account])',{account,role,reason:'role_assignment'},op);await expect.poll(async()=>Number((await queryWith(connect,'SELECT count(*) n FROM account_roles WHERE account_id=$1 AND role_id=$2',[account,role]))[0].n),{message:`${op} persists`}).toBe(op==='grant'?1:0);}
export async function audit(page,operation,target,{lang}={}){const rows=await query('SELECT actor,request_id FROM audit_log WHERE action=$1 AND target=$2 ORDER BY created_at DESC',[operation,target]);expect(rows.length,`${operation} emits audit evidence`).toBeGreaterThan(0);for(const row of rows){const actor=row.actor;expect((await page.goto(`/admin/console/audit?${new URLSearchParams({admin:actor,operation,target,request_id:row.request_id,...(lang?{lang}:{})})}`)).status(),'audit console opens').toBe(200);const main=page.locator('main');await expect(main,'audit exposes action').toContainText(operation);await expect(main,'audit exposes actor').toContainText(actor);await expect(main,'audit exposes target').toContainText(target);}}

export async function rolePage(page,id){await page.goto('/admin/roles');for(let n=0;n<10000;n++){if(await page.locator(`select[name=role] option[value="${id}"]`).count())return;const next=page.locator('a[href^="/admin/roles?after="]');expect(await next.count(),'role remains discoverable through keyset pagination').toBe(1);await next.click();}throw new Error('role pagination exceeded bound');}

export async function queryWith(connect, sql, args = []) {
 const db = connect();
 try { return (await db.query(sql,args)).rows; }
 finally { await db.end(); }
}

export async function enrollMfa(page,lang,account){
 await page.goto(`/${lang}/mfa`);
 await submit(page,'form[action$="/mfa/enroll"]',{password:account.password});
 account.totpSecret = (await page.locator('main .op-prose').innerText()).trim();
 const totp = new OTPAuth.TOTP({secret: account.totpSecret, algorithm: 'SHA1', digits: 6, period: 30});
 await submit(page,'form[action$="/mfa/confirm"]',{
   password: account.password, code: totp.generate(),
 });
 await expect(page.locator('textarea[readonly]').first()).toBeVisible();
 return page.locator('textarea[readonly]').allTextContents();
}

export async function loginWithRecoveryCode(page,lang,account,code){
 await login(page,lang,account);
 await expect(page).toHaveURL(/mfa\/challenge/);
 await submit(page,'form[action$="/mfa/challenge"]',{code});
}

export async function expectLoginRedirect(page,path){
 const response=await page.request.get(path,{maxRedirects:0});
 expect(response.status(),`revoked session accessing ${path}`).toBe(303);
 expect(response.headers().location).toBe(`/login?next=${encodeURIComponent(path)}`);
}

export async function freshTotpCode(account, connect = pool) {
 const [{last_step: lastStep}] = await queryWith(connect, `
   SELECT m.last_step FROM account_mfa_totp m JOIN accounts a ON a.id=m.account_id
   WHERE a.email=$1 AND m.confirmed
 `, [account.email]);
 const totp = new OTPAuth.TOTP({secret: account.totpSecret, algorithm: 'SHA1', digits: 6, period: 30});
 const period = totp.period * 1000;
 const current = Math.floor(Date.now() / period);
 const next = Math.max(current, Number(lastStep) + 1);
 if (next <= current + 1) return totp.generate({timestamp: next * period});

 // Simulate elapsed time for a new confirmation after exhausting the current window.
 // Callers exercising replay submit the original code without calling this helper.
 const reset = await queryWith(connect, `
   UPDATE account_mfa_totp m SET last_step=$3
   FROM accounts a WHERE a.id=m.account_id AND a.email=$1
     AND m.confirmed AND m.last_step=$2
   RETURNING m.account_id
 `, [account.email, lastStep, current - 1]);
 expect(reset).toHaveLength(1);
 return totp.generate();
}

export async function sudoFields(account, connect = pool) {
 const fields = {current_password: account.password};
 if (account.totpSecret) fields.totp = await freshTotpCode(account, connect);
 return fields;
}

export async function confirmStaffPassword(page,lang,account,connect = pool){
 expect(Boolean(account.totpSecret), 'staff fixture has an enrolled authenticator').toBe(true);
 await page.goto(`/${lang}/account/sudo?return_to=roles`);
 await submit(page,'main form',await sudoFields(account, connect));
 await expect(page).toHaveURL(/\/admin\/roles$/);
}

export async function isolatedAdmin(browser,info){
 return isolatedStaff(browser,info,'platform_admin');
}

export async function isolatedSeededAdmin(browser, info) {
 const account = await seededAccount(info.project.metadata.locale);
 return isolatedStaff(browser, info, 'platform_admin', account);
}

export async function isolatedStaff(browser,info,roleKey,seededAccount){
 const lang=info.project.metadata.locale;
 const context=await browser.newContext({baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',ignoreHTTPSErrors:true,viewport:info.project.use.viewport,locale:lang});
 try{
  const page=await context.newPage();
  const account=seededAccount??(await register(page,lang));
  const grants=await query("INSERT INTO account_roles(account_id,role_id) SELECT a.id,r.id FROM accounts a CROSS JOIN roles r WHERE a.email=$1 AND r.key=$2 RETURNING role_id",[account.email,roleKey]);
  expect(grants).toHaveLength(1);
  await login(page,lang,account);
  const codes=await enrollMfa(page,lang,account);
  const mainCodes=page.locator('main textarea[readonly]');
  await expect(mainCodes.first()).toBeVisible();
  const shownCodes=await mainCodes.allTextContents();
  expect(shownCodes.length===codes.length && shownCodes.every((code,index)=>code===codes[index]),
    'recovery codes are displayed in the main content').toBe(true);
  await loginWithRecoveryCode(page,lang,account,codes[0]);
  await confirmStaffPassword(page,lang,account);
  return {context,page,account,password:account.password,codes};
 }catch(error){await context.close();throw error;}
}

async function seed(entity, input) {
 const portal = fileURLToPath(new URL('../', import.meta.url));
 const binary = process.env.PORTAL_E2E_BINARY ||
   path.resolve(process.env.CARGO_TARGET_DIR || path.join(portal, 'target'), 'debug/oteryn-portal');
 const database = pool();
 const result = spawnSync(binary, ['seed', entity, JSON.stringify(input)], {
   cwd: portal, encoding: 'utf8',
   env: {...process.env, OTERYN_DATABASE_URL: database.options.connectionString, OTERYN_ENV: 'testing'},
 });
 await database.end();
 expect(result.status, `seed CLI provisioned ${entity}`).toBe(0);
 return JSON.parse(result.stdout);
}

export async function seededAccount(lang) {
 const account = {email: `${unique()}@example.invalid`, password: password(), locale: lang};
 const {accountId} = await seed('account', account);
 return {...account, id: accountId};
}

export async function seededMfaAccount(lang) {
 const account = await seededAccount(lang);
 const {recoveryCodes, totpSecret} = await seed('account-mfa', {accountId: account.id, password: account.password});
 expect(recoveryCodes.length, 'MFA seed issued the recovery codes').toBe(8);
 return {...account, recoveryCode: recoveryCodes[0], totpSecret};
}

async function postSessionForm(page, route, fields) {
 expect((await page.goto(route, {waitUntil: 'domcontentloaded'})).status()).toBe(200);
 await csrfRejected(page, route, fields);
 const csrf = await page.locator(`main form:is([action="${route}"], [method=post]:not([action])) input[name=_csrf]`).inputValue();
 return page.request.post(route, {
   form: {...fields, _csrf: csrf},
   headers: {origin: new URL(page.url()).origin},
   maxRedirects: 0,
 });
}

export async function seededLogin(page, lang, account) {
 await waitForLoginBudget();
 const login = await postSessionForm(page, `/${lang}/login`, {
   email: account.email, password: account.password,
 });
 expect(login.status()).toBe(302);
 if (account.recoveryCode) {
   const challenge = `/${lang}/mfa/challenge`;
   expect(login.headers().location).toBe(challenge);
   const mfa = await postSessionForm(page, challenge, {code: account.recoveryCode});
   expect(mfa.status()).toBe(302);
   expect(mfa.headers().location).toBe(`/${lang}/`);
 } else {
   expect(login.headers().location).toBe(`/${lang}/`);
 }
}

export async function seededSudo(page, lang, account) {
 const result = await postSessionForm(page, `/${lang}/account/sudo`, await sudoFields(account));
 expect(result.status()).toBe(302);
 expect(result.headers().location).toBe(`/${lang}/account/security`);
}

export async function seededStaff(page, lang, role) {
 const account = await seededMfaAccount(lang);
 await query('INSERT INTO account_roles(account_id, role_id) SELECT $1, id FROM roles WHERE key=$2', [account.id, role]);
 await seededLogin(page, lang, account);
 return account.id;
}
