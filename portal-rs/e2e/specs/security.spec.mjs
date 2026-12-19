import {test,expect} from '../fixtures.mjs';
import {register,login,logout,submit,seedPasswordRange,csrfRejected,isolatedClientSourceHeaders,waitForLoginBudget,pool,exportOptions} from '../helpers.mjs';
import crypto from 'node:crypto';

test('privacy changes persist and account export contains the owning account',async({page},info)=>{
 const lang=info.project.metadata.locale;const account=await register(page,lang);await login(page,lang,account);
 await page.goto(`/${lang}/account/privacy`);
 await page.locator('[name=locale]').selectOption(lang);
 await submit(page,'main form',{public_account_association:true,public_status_visible:true});
 await page.reload();
 await expect(page.locator('[name=public_account_association]')).toBeChecked();
 await expect(page.locator('[name=public_status_visible]')).toBeChecked();
 await page.goto(`/${lang}/account/sudo`);
 await submit(page,'main form',{current_password:account.password});
 const exported=await page.request.post(`/${lang}/account/privacy/export`,await exportOptions(page,lang));
 expect(exported.status()).toBe(200);
 expect(exported.headers()['cache-control']).toContain('no-store');
 expect(await exported.text()).toContain(account.email);
});

test('sessions: revoke other browser sessions and refuse the revoked cookie',async({page,browser},info)=>{
 const lang=info.project.metadata.locale;const account=await register(page,lang);await login(page,lang,account);
 const context=await browser.newContext({ignoreHTTPSErrors:true,viewport:info.project.use.viewport,locale:info.project.metadata.locale,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443'});
 const other=await context.newPage();await login(other,lang,account);
 await page.goto(`/${lang}/account/sessions`);
 await submit(page,'main form[action$="/others"]');
 await other.goto('/account');
 await expect(other).toHaveURL(/login/);
 await context.close();
});

test('password change requires sudo, revokes sessions and accepts the new password',async({page},info)=>{
 const lang=info.project.metadata.locale;const account=await register(page,lang);await login(page,lang,account);
 await page.goto(`/${lang}/account/sudo`);
 await submit(page,'main form',{current_password:account.password});
 await page.goto(`/${lang}/password/change`);
 const next = await seedPasswordRange();
 await submit(page,'main form',{current_password:account.password,password:next,password_confirmation:next});
 await expect(page).toHaveURL(/login/);
 await login(page,lang,{...account,password:next});
 await expect(page).not.toHaveURL(/login/);
});

test('login rate limit refuses the sixth wrong password and supplies Retry-After',async({page},info)=>{
 const lang=info.project.metadata.locale;
 await page.goto(`/${lang}/login`);
 await csrfRejected(page,`/${lang}/login`);
 const token=await page.locator('[name=_csrf]').inputValue();
 const email=`limit-${crypto.randomUUID()}@local.test`;
 await waitForLoginBudget(6);
 const statuses=[];let last;
 for(let i=0;i<6;i++){
   last=await page.request.post(`/${lang}/login`,{form:{_csrf:token,email,password:'Wrong local password!'},headers:{origin:new URL(page.url()).origin},maxRedirects:0});
   statuses.push(last.status());
 }
 expect(statuses).toEqual([302,302,302,302,302,429]);
 expect(Number(last.headers()['retry-after'])).toBeGreaterThan(0);
});


test('recovery key: one-time reset revokes sessions; regenerate and revoke',async({page,browser},info)=>{
 test.setTimeout(240_000);
 const lang=info.project.metadata.locale, account=await register(page,lang);
 await login(page,lang,account);
 await page.goto(`/${lang}/account/recovery-key`);
 await submit(page,'main form',{current_password:account.password});
 const key=(await page.locator('.op-code').innerText()).trim();
 expect(key.length).toBeGreaterThan(30);
 await submit(page,'main form',{current_password:account.password,recovery_key:key});
 await page.goto(`/${lang}/account/recovery-key`);
 await expect(page.locator('.op-code')).toHaveCount(0);
 const db=pool();
 const otherContext=await browser.newContext({viewport:info.project.use.viewport,locale:lang,baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443'});
 try {
  const state=async()=> (await db.query('SELECT r.confirmed_at,r.used_at,r.revoked_at,a.password_hash FROM account_recovery_keys r JOIN accounts a ON a.id=r.account_id WHERE a.email=$1',[account.email])).rows[0];
  const before=await state();expect(before.confirmed_at).toBeTruthy();
  const other=await otherContext.newPage();await login(other,lang,account);
  await logout(page,lang);
  await page.goto(`/${lang}/recovery-key`);
  const next = await seedPasswordRange();
  await page.setExtraHTTPHeaders(isolatedClientSourceHeaders());
  const recoveryPost = r => r.request().method() === 'POST' && new URL(r.url()).pathname === `/${lang}/recovery-key`;
  const response = page.waitForResponse(recoveryPost);
  await submit(page,'main form',{email:account.email,recovery_key:key,password:next,password_confirmation:next});
  const recovered=await response;expect(recovered.status()).toBe(302);expect(recovered.headers().location).toBe(`/${lang}/login`);
  const after=await state();expect(after.used_at).toBeTruthy();expect(after.password_hash).not.toBe(before.password_hash);
  await other.goto('/account');await expect(other).toHaveURL(/login/);
  await page.goto(`/${lang}/recovery-key`);
  const replay = await seedPasswordRange('replay');
  const replayResponse = page.waitForResponse(recoveryPost);
  await submit(page,'main form',{email:account.email,recovery_key:key,password:replay,password_confirmation:replay});
  expect((await replayResponse).status()).toBe(302);
  await page.setExtraHTTPHeaders({});
  await expect(page).toHaveURL(new RegExp(`/${lang}/recovery-key$`));
  expect((await state()).password_hash).toBe(after.password_hash);
  await login(page,lang,account);await expect(page).toHaveURL(/login/);
  await login(page,lang,{...account,password:next});await expect(page).not.toHaveURL(/login/);
  await page.goto(`/${lang}/account/recovery-key`);
  await submit(page,'main form',{current_password:next});
  const replacement=(await page.locator('.op-code').innerText()).trim();expect(replacement).not.toBe(key);
  await submit(page,'main form',{current_password:next,recovery_key:replacement});
  await page.goto(`/${lang}/account/recovery-key`);
  await csrfRejected(page,`/${lang}/account/recovery-key/revoke`,{current_password:next});
  await page.locator('[name=current_password]').fill(next);
  // Revoking the confirmed key also needs that key as the step-up.
  await page.locator('[name=step_up]').fill(replacement);
  await page.locator('button[formaction$="/revoke"]').click();
  expect((await state()).revoked_at).toBeTruthy();
 } finally {await otherContext.close();await db.end();}
});


test('the account export link continues from password confirmation to the download',async({page},info)=>{
 const lang=info.project.metadata.locale;
 const account=await register(page,lang);
 await login(page,lang,account);
 const exportPath=`/${lang}/account/privacy/export`;
 const confirmation=`/${lang}/account/sudo?return_to=export`;
 const gated=await page.request.get(exportPath,{maxRedirects:0});
 expect(gated.status()).toBe(303);
 expect(gated.headers().location).toBe(confirmation);
 expect(gated.headers()['content-disposition']).toBeUndefined();
 expect((await page.goto('/account')).status()).toBe(200);
 await page.locator(`nav[data-panel="player"] a[href="${exportPath}"]`).click();
 await expect(page).toHaveURL(url=>url.pathname+url.search===confirmation);
 const [response]=await Promise.all([
  page.waitForResponse(response=>response.request().method()==='POST'
    && new URL(response.url()).searchParams.get('return_to')==='export'
    && response.status()!==403),
  submit(page,'main form',{current_password:account.password}),
 ]);
 expect(response.status()).toBe(302);
 expect(response.headers().location).toBe(exportPath);
 await expect(page).toHaveURL(exportPath);
 await expect(page.locator('main form[method="post"]')).toBeVisible();
});
