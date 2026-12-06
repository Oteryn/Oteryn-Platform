import {test,expect} from '../fixtures.mjs';
import {csrfRejected,register,login,submit,pool} from '../helpers.mjs';
import {paidTopup,uuid7} from '../staff-commerce-helpers.mjs';
import {isolatedSeededAdmin} from '../staff-rbac-helpers.mjs';

test('staff reconciles a paid test intent and records the audit; bad intent refused',async({page,browser},info)=>{
 const lang=info.project.metadata.locale;
 const account=await register(page,lang);await login(page,lang,account);
 const {context:staff,page:admin}=await isolatedSeededAdmin(browser,info);
 const db=pool();
 try {
  const paid=await paidTopup(page,lang,db);
  expect((await admin.goto('/admin/commerce')).status()).toBe(200);
  await expect(admin.locator('form[action="/admin/commerce/reconcile"]')).toHaveCount(0);
  const review=admin.locator('a[href^="/admin/commerce/reconcile?lang="]');
  await review.click();
  const lookup=admin.locator('form[method=get]');
  await lookup.locator('[name=id]').fill(paid.payment_intent_id);
  const [lookupResponse]=await Promise.all([
   admin.waitForResponse(response=>response.request().isNavigationRequest()
    && new URL(response.url()).searchParams.get('id')===paid.payment_intent_id),
   lookup.getByRole('button').click(),
  ]);
  expect(lookupResponse.status()).toBe(200);
  const selector='form[method=post][action^="/admin/commerce/reconcile?"]';
  const form=admin.locator(selector);
  await expect(form.locator('[name=version]')).toHaveValue(/^[a-f0-9]{64}$/);
  const request=await form.locator('[name=request_id]').inputValue();
  await form.locator('[name=reason]').selectOption('evidence_reviewed');
  const reviewFields=await form.evaluate(form=>Object.fromEntries(new FormData(form)));
  const action=await form.getAttribute('action');
  const reconciliationResponse=admin.waitForResponse(r=>r.request().method()==='POST'&&new URL(r.url()).pathname==='/admin/commerce/reconcile'&&r.request().postData()?.includes('_csrf='));
  await submit(admin,selector);
  const reconciled=await reconciliationResponse;
  expect(reconciled.status(),`reconciliation response: ${reconciled.status()===303?'redirect':await reconciled.text()}`).toBe(303);
  const detail=new URL(reconciled.headers().location,admin.url());
  expect(detail.pathname).toBe('/admin/commerce/reconcile');
  expect(detail.searchParams.get('id')).toBe(paid.payment_intent_id);
  await expect(admin,'reconciliation returns to the reviewed payment').toHaveURL(detail.href);
  expect((await db.query('SELECT after FROM audit_log WHERE request_id=$1 AND target=$2',[request,paid.payment_intent_id])).rows.length,'reconciliation audit persisted').toBeGreaterThan(0);
  const operation=(await db.query('SELECT result FROM commerce_operations WHERE id=$1',[request])).rows[0];
  expect(operation.result,'supported reconciliation commits resolution').toMatchObject({resolution_code:'reviewed_no_payment_state_change'});
  const unknown='00000000-0000-7000-8000-000000000001';
  const unknownReview={...reviewFields,id:unknown,request_id:uuid7()};
  await csrfRejected(admin,action,unknownReview);
  const refusal=await admin.request.post(action,{
   form:unknownReview,headers:{origin:detail.origin},maxRedirects:0,
  });
  expect(refusal.status(),'unknown intent is invalid').toBe(422);
  expect((await db.query('SELECT count(*)::int n FROM commerce_operations WHERE target_id=$1 AND result IS NOT NULL',[unknown])).rows[0].n).toBe(0);
 } finally {await staff.close();await db.end();}
});
