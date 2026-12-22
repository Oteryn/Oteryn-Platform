import crypto from 'node:crypto';
import fs from 'node:fs';
import https from 'node:https';
import path from 'node:path';
import {TOTP,Secret} from 'otpauth';
import {expect} from './fixtures.mjs';
import {register,login,submit,pool,csrfRejected} from './helpers.mjs';
import {enrollMfa,query,seededStaff,staffState,sudoFields} from './staff-rbac-helpers.mjs';
import {uuid7} from './support/bazaar-game.mjs';
export {uuid7};
export async function actor(browser,info,{staff=false,mfa=false,funded=false}={}) {
 const lang=info.project.metadata.locale;
 const context=await browser.newContext({baseURL:process.env.PORTAL_E2E_ORIGIN||'https://localhost:18443',locale:lang,viewport:info.project.use.viewport});
 const page=await context.newPage();
 try {
  if(staff){
   await seededStaff(page,lang,'platform_admin');
   return {context,page};
  }
  const account=await register(page,lang);await login(page,lang,account);
  const db=pool();let id;
  try{id=(await db.query('SELECT id FROM accounts WHERE email=$1',[account.email])).rows[0].id;}finally{await db.end();}
  if(mfa){
   const [recovery]=await enrollMfa(page,lang,account);
   await login(page,lang,account);await expect(page,'seller must complete MFA').toHaveURL(/mfa\/challenge/);
   await submit(page,'main form[action$="/mfa/challenge"]',{code:recovery});
   await page.goto(`/${lang}/account/sudo`);await submit(page,'main form',await sudoFields(account));
  }
  if(funded){
   await page.goto(`/${lang}/shop/coins`);const operation=await page.locator('main form[action$="/shop/coins"] [name=operation]').inputValue();
   await submit(page,'main form[action$="/shop/coins"]');
   const db=pool();try{
    const t=(await db.query('SELECT t.*,p.provider_reference FROM store_web_topups t JOIN payment_intents p ON p.id=t.payment_intent_id WHERE t.operation_id=$1',[operation])).rows[0];
    const body=JSON.stringify({event_id:crypto.randomUUID(),intent_id:t.payment_intent_id,provider_reference:t.provider_reference,amount:{minor_units:250,currency:'PLN'},state:'succeeded'});
    const signature=crypto.createHmac('sha256',process.env.OTERYN_SHOP_TEST_PAYMENT_KEY).update(body).digest('base64');
    expect((await page.request.post('/__test/payments/webhook',{data:body,headers:{'content-type':'application/json','x-test-payment-signature':signature}})).status()).toBe(204);
    await expect.poll(async()=>Number((await db.query('SELECT count(*) n FROM wallet_entries WHERE operation_id=$1',[t.payment_intent_id])).rows[0].n),{message:'checkout must credit bidder through the worker',timeout:30000}).toBe(1);
   }finally{await db.end();}
  }
  return {context,page,account,id};
 }catch(error){await context.close();throw error;}
}
export async function listing(seller,buyer,lang,kind='item') {
 const character=uuid7(),asset=kind==='character'?character:uuid7(),destination=uuid7();
 const seeded=await seller.page.request.post('/__bazaar_game/seed',{data:{seller:seller.id,buyer:buyer.id,kind,asset_id:asset,seller_character_id:character,buyer_character_id:destination}});
 expect(seeded.status(),'existing fake Game must seed the asset').toBe(201);
 await seller.page.goto(`/${lang}/account/bazaar/sell`);
 // Coin maturity folds the currency into the auction type; every lot here is priced in coins.
 const paired=await seller.page.locator('[name=currency][value=PAIR]').count();
 await seller.page.locator('[name=kind]').selectOption(paired?`${kind}-coins`:kind);
 await submit(seller.page,'main form',{world_id:'0192a000-0000-7000-8000-000000000012',seller_character_id:character,asset_id:asset,expected_revision:'7',quantity:'1',definition_key:'fixture-sword',definition_revision:'v1',starting_bid:'100',duration_days:'1',publish_snapshot:true});
 await expect(seller.page,'listing must be persisted before activation').toHaveURL(/\/bazaar\/[a-f0-9-]+$/);
 const id=new URL(seller.page.url()).pathname.split('/').at(-1);
 await expect.poll(async()=>{await seller.page.reload();return seller.page.locator(`[data-listing="${id}"]`).getAttribute('data-state');},{message:'Game receipt must activate listing',timeout:45000,intervals:[1000]}).toBe('active');
 return {id,asset,destination,url:`/${lang}/bazaar/${id}`};
}
export async function post(page,target,fields) {
 await csrfRejected(page,target,fields);
 const token=await page.locator('input[name=_csrf]').first().inputValue();
 return page.request.post(target,{form:{...fields,_csrf:token},headers:{origin:new URL(page.url()).origin},maxRedirects:0});
}

export async function gamePost(route, payload, identity) {
  const origin = new URL(process.env.PORTAL_ACCOUNT_CLOSURE_BASE_URL);
  expect(origin.hostname).toBe('127.0.0.1');
  const directory = path.dirname(process.env.OTERYN_INTERNAL_TLS_CERT_FILE);
  const raw = JSON.stringify(payload);

  return new Promise((resolve, reject) => {
    const request = https.request(new URL(route, origin), {
      method: 'POST',
      agent: false, // see gamePeer in outbox-helpers.mjs
      ca: fs.readFileSync(process.env.OTERYN_INTERNAL_TLS_CLIENT_CA_FILE),
      cert: fs.readFileSync(path.join(directory, identity + '.pem')),
      key: fs.readFileSync(path.join(directory, identity + '-key.pem')),
      minVersion: 'TLSv1.3',
      maxVersion: 'TLSv1.3',
      ALPNProtocols: ['http/1.1'],
      headers: {'content-type': 'application/json', 'content-length': Buffer.byteLength(raw)},
      timeout: 5000,
    }, response => {
      let body = '';
      response.setEncoding('utf8');
      response.on('data', chunk => { body += chunk; });
      response.on('end', () => resolve({status: response.statusCode, body}));
    });
    request.on('error', reject);
    request.on('timeout', () => request.destroy(new Error('Local Game exchange timed out')));
    request.end(raw);
  });
}

export async function publishFixturePortfolio(account, character = uuid7(), world) {
 const [{ id }] = world ? [{ id: world }] : await query(
  "SELECT id FROM world_status WHERE name='Local Bazaar World'",
 );
 const { name } = await publishPortfolio({account_id: account, character_id: character, world_id: id});
 return { character, world: id, name };
}

export async function publishEmptyFixturePortfolio(account) {
 await publishPortfolio({account_id: account});
}

async function publishPortfolio(input) {
 const response = await fetch(new URL('/portfolio', process.env.PORTAL_E2E_GAME_CLOSURE_CONTROL_URL), {
  method: 'POST',
  headers: {'content-type': 'application/json'},
  body: JSON.stringify(input),
 });
 expect(response.status, 'ownership fixture is published').toBe(200);
 return response.json();
}

export async function removeItemRestrictionFixture(id) {
 const db = pool();
 try {
  const connection = await db.connect();
  try {
   await connection.query('BEGIN');
   // Only teardown in the disposable harness may remove this append-only row.
   await connection.query('ALTER TABLE bazaar_item_restrictions DISABLE TRIGGER bazaar_item_policy_immutable');
   await connection.query('DELETE FROM bazaar_item_restrictions WHERE id=$1', [id]);
   await connection.query('ALTER TABLE bazaar_item_restrictions ENABLE TRIGGER bazaar_item_policy_immutable');
   await connection.query('COMMIT');
  } catch (error) {
   await connection.query('ROLLBACK');
   throw error;
  } finally {
   connection.release();
  }
 } finally {
  await db.end();
 }
}
