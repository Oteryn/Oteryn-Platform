import { expect } from '@playwright/test';
import pg from 'pg';
import crypto from 'node:crypto';
import { readFileSync } from 'node:fs';
import dns from 'node:dns';
import { pinLoopback, withoutPostgresDefaults } from './postgres-url.mjs';
dns.setDefaultResultOrder('ipv4first');
export const password = () => `Local!${crypto.randomBytes(18).toString('hex')}`;
function validateDisposableDatabaseUrl(value) {
 if (!value) throw new Error('Set PORTAL_E2E_DATABASE_URL to the disposable local database');
 let url;
 try {
   url = new URL(value);
 } catch {
   throw new Error('Fixtures require a valid PostgreSQL URL');
 }
 if (!['postgres:', 'postgresql:'].includes(url.protocol)
     || !['localhost', '127.0.0.1', '[::1]'].includes(url.hostname)
     || !/^\/portal_e2e_[a-zA-Z0-9_]+$/.test(url.pathname)) {
   throw new Error('Fixtures require a local portal_e2e_ database');
 }
 const sslmode = url.searchParams.getAll('sslmode');
 if (url.hash || [...url.searchParams.keys()].some(key => key !== 'sslmode')
     || sslmode.length > 1
     || (sslmode.length && !['disable', 'prefer', 'require', 'verify-ca', 'verify-full'].includes(sslmode[0]))) {
   throw new Error('Fixture PostgreSQL URLs may only specify one SSL mode and no destination overrides');
 }
 pinLoopback(url);
 return url;
}
function withDefaultPort(url) {
 url.port ||= '5432';
 return url.href;
}
export function disposableDatabaseUrl(env = process.env) {
 return withDefaultPort(validateDisposableDatabaseUrl(env.PORTAL_E2E_DATABASE_URL || env.OTERYN_DATABASE_URL));
}
export function disposableDatabaseEnv(env = process.env) {
 return { ...withoutPostgresDefaults(env), OTERYN_DATABASE_URL: disposableDatabaseUrl(env) };
}
// Cross-runtime fixture commands require the same explicit destination.
export function fixtureDatabaseURL(value = process.env.PORTAL_E2E_DATABASE_URL || process.env.OTERYN_DATABASE_URL) {
  const url = validateDisposableDatabaseUrl(value);
  if (url.search) throw new Error('Fixture commands require PostgreSQL URLs without query parameters');
  return url.href;
}
export function fixtureDatabaseEnv(value, overrides = {}) {
  const env = withoutPostgresDefaults({ ...process.env, ...overrides });
  return { ...env, OTERYN_DATABASE_URL: fixtureDatabaseURL(value) };
}
export const pool = (connectionString) => new pg.Pool({
 connectionString: connectionString === undefined
   ? disposableDatabaseUrl()
   : withDefaultPort(validateDisposableDatabaseUrl(connectionString)),
});
export async function csrfRejected(page, action, fields={}) {
  const clean=Object.fromEntries(Object.entries(fields).filter(([key,value])=>!['_csrf','csrf'].includes(key) && value!==undefined));
  const payload=new URL(action,page.url()).pathname==='/admin/media'?{multipart:{reason:clean.reason || 'Check upload CSRF protection',alt_text:'Local test image',image:{name:'local.png',mimeType:'image/png',buffer:Buffer.from('iVBORw0KGgoAAAANSUhEUgAAABQAAAAUCAYAAACNiR0NAAAAHklEQVR4nGNQzrP5T03MMGrgqIGjBo4aOGrgSDUQANpkzt/P0xIDAAAAAElFTkSuQmCC','base64')}}}:{form:clean};
  const target=new URL(action,page.url());
  const signedMail=/^\/(pl|en)\/unsubscribe$/.test(target.pathname);
  if(signedMail) {
    // One-click mail authenticates with the signed URL token instead of a session.
    // Remove that token too and require its precise invalid-token refusal.
    target.searchParams.delete('token');
    delete clean.token;
  }
  const response=await page.request.post(target.href,{
    ...payload,headers:{origin:new URL(page.url()).origin,connection:'close'},maxRedirects:0,
  });
  try {
    expect(response.status(), `missing authorization token: ${target.pathname}`).toBe(signedMail?422:403);
  } finally {
    await response.dispose();
  }
}
export async function submit(page, selector='main form', values={}, { timeout=30_000 }={}) {
  const form=page.locator(selector).first();
  const action=await form.getAttribute('action') || new URL(page.url()).pathname;
  const fields=await form.evaluate(f=>Object.fromEntries(new FormData(f)));
  await csrfRejected(page,action,{...fields,...values,_csrf:undefined});
  for(const [name,value] of Object.entries(values)) {
    const input=form.locator(`[name="${name}"]`);
    if(await input.getAttribute('type')==='checkbox') await input.setChecked(Boolean(value));
    else await input.fill(value);
  }
  await form.locator('button[type=submit], button:not([type])').first().click({timeout});
  // A form navigation can commit before its response has been parsed.
  await page.waitForLoadState('domcontentloaded');
}
export async function mailLink(page,email,pattern,timeout=30_000) {
  let found;
  await expect.poll(async()=>{
    const response=await page.request.get('/__mail');
    const messages=await response.json();
    for (const message of messages.filter(m => m.to.includes(email)).reverse()) {
      const raw = message.raw.replace(/=\r?\n/g, '').replace(/=3D/g, '=');
      found = raw.match(pattern)?.[0];
      if (found) return true;
    }
    return false;
  },{timeout}).toBe(true);
  return found;
}
// Public synthetic fixture inputs and their precomputed breach-provider ranges.
const signupPrefixes = [
  '64183', 'CF326', '6673D', '8A6D8', '8EF96', '952BA', '5A814', 'B5F03',
  '285F9', '59C69', 'BAB68', '1A6FA', '583A3', '934BF', 'EB6DF', '1A926',
];
const passwordFixtures = {
  changed: ['OterynTestCorpusChanged!2026', '57A2F'],
  replay: ['OterynTestCorpusReplay!2026', 'BF3D5'],
};
let signupIndex = 0;

export async function seedPasswordRange(fixture = 'changed') {
  const [value, prefix] = fixture === 'signup'
    ? [`OterynTestCorpusSignup!2026-${String(signupIndex).padStart(2, '0')}`, signupPrefixes[signupIndex]]
    : passwordFixtures[fixture];
  if (fixture === 'signup') signupIndex = (signupIndex + 1) % signupPrefixes.length;
  await seedBreachRange(prefix, []);
  return value;
}
export async function seedBreachRange(prefix, suffixes) {
  const db=pool();
  try {
    // Challenge requests and failed proofs can spend budget before signup reaches the registration handler.
    await expect.poll(async () => {
      const {rows: [{count}]} = await db.query(`
        SELECT COALESCE(max(count), 0)::int AS count
        FROM web_rate_limits
        WHERE limiter_name IN ('identity-registration', 'identity-registration-attempt', 'identity-registration-challenge')
          AND window_start = date_trunc('minute', clock_timestamp())
      `);
      return count;
    }, {timeout: 65_000, intervals: [1000]}).toBeLessThan(5);
    await db.query('UPDATE registration_abuse_policy SET enabled=true WHERE singleton=true');
    await db.query("INSERT INTO world_status(id,name) SELECT uuidv7(),'Local Browser World' WHERE NOT EXISTS(SELECT 1 FROM world_status)");
    const result=await db.query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,$2::text[],now()+interval '1 hour',true,pg_current_xact_id()) ON CONFLICT(prefix) DO UPDATE SET suffixes=EXCLUDED.suffixes,expires_at=EXCLUDED.expires_at,complete=true,complete_xact=pg_current_xact_id()",[prefix,suffixes]);
    expect(result.rowCount).toBe(1);
  } finally { await db.end(); }
}
export async function selectSignupCharacter(page, selector = 'main form[action$="/register"]') {
  const form = page.locator(selector);
  const world = form.locator('select[name=world]');
  if (!(await world.count())) return false;
  // Keep the portal's suggested name and choose an available world.
  const worldId = await world.locator('option:not([value=""])').first().getAttribute('value');
  await world.selectOption(worldId);
  await form.locator('select[name=sex]').selectOption('Female');
  await form.locator('select[name=vocation]').selectOption('Monk');
  return true;
}
export async function register(page,lang,email=`browser-${crypto.randomUUID()}@local.test`) {
  const pass = await seedPasswordRange('signup');
  await page.setExtraHTTPHeaders(isolatedClientSourceHeaders());
  const registration=await page.goto(`/${lang}/register`);
  expect(registration.status()).toBe(200);
  await page.locator('[name=work_token]').waitFor({state:'attached'});
  const createsCharacter = await selectSignupCharacter(page);
  const [submitted] = await Promise.all([
    page.waitForResponse(response => response.url() === registration.url()
      && response.request().method() === 'POST' && response.request().isNavigationRequest(),
    {timeout: 90_000}),
    submit(page, 'main form[action$="/register"]', {
      email, password: pass, password_confirmation: pass, terms: true, privacy: true,
    }),
  ]);
  expect(submitted.status(), 'registration form submission').toBe(303);
  await expect(page).toHaveURL(new RegExp(`/${lang}/register/check-inbox`),{timeout:90_000});
  const verificationUrl = new URL(`/${lang}/verify-email`, registration.url());
  const verificationPath = verificationUrl.href.replace(/[\^$.*+?()[\]{}|\\]/g, '\\$&');
  const link = await mailLink(page, email, new RegExp(verificationPath + '\\?token=[a-f0-9]+'));
  // Reserve room for the verification GET and form submissions in the current minute.
  const db=pool();
  try {
    await expect.poll(async()=>Number((await db.query("SELECT COALESCE(max(count),0) AS count FROM web_rate_limits WHERE limiter_name='identity-verification-source' AND window_start=date_trunc('minute',clock_timestamp())")).rows[0].count),{timeout:65000,intervals:[1000]}).toBeLessThanOrEqual(7);
    const verification=await page.goto(link);
    expect(verification.status(),'email verification page opens').toBe(200);
    const form=page.locator('main form');
    if(await form.count()) await submit(page, 'main form', { password: pass });
    if (createsCharacter) {
      // These accounts are fixtures for other flows. Release each signup's
      // pending queue slot after verification since local Game leaves it pending.
      const {rowCount} = await db.query(
        `DELETE FROM character_commands c USING accounts a
         WHERE a.email=$1 AND a.status='active' AND c.account_id=a.id
           AND c.request_key='signup-create:' || a.id::text
           AND c.command='CreateCharacter' AND c.state='PENDING'`, [email],
      );
      expect(rowCount, 'verified fixture account has one pending signup command').toBe(1);
    }
  } finally {await db.end();}
  return {email,password:pass};
}
export async function logout(page,lang) {
 await page.goto(`/${lang}/`);
 const formSelector = 'form[action$="/logout"]';
 const form = page.locator(formSelector).first();
 if (!await form.count()) return;
 const menu = page.locator('#portal-menu-toggle');
 if (await menu.isVisible()) await menu.click();
 if (!await form.isVisible()) {
  // The account link opens a dialog, or navigates to the account page where no dialog exists;
  // let either finish so a cancelled navigation cannot replace the session cookie later.
  await page.locator('[data-account-link]').click();
  await page.waitForLoadState('load');
  if (!await form.isVisible() && await menu.isVisible()) await menu.click();
  await expect(form).toBeVisible();
 }
 // Wait until the server has ended the session; a later page load would otherwise race the rotation.
 const ended = page.waitForResponse(response => response.request().method() === 'POST'
  && new URL(response.url()).pathname.endsWith('/logout') && response.status() < 400);
 await submit(page, `${formSelector}:visible`);
 await ended;
 await page.waitForLoadState();
}
// Character directory reads return a definitive 404 once a fresh watermark
// covers an unknown subject. Cold-projection tests need the watermark to expire.
export async function waitForColdPublicProfiles() {
  const db = pool();
  try {
    await expect.poll(async () => {
      const { rows: [{ fresh }] } = await db.query(`SELECT EXISTS (
        SELECT 1 FROM public_snapshots w JOIN public_projection_state s ON s.id=1 AND w.epoch=s.highest_epoch
        WHERE w.family='character_profile' AND w.is_watermark AND w.subject=''
          AND w.watermark BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint-29
                              AND floor(extract(epoch FROM statement_timestamp()))::bigint+1
      ) AS fresh`);
      return fresh;
    }, {timeout: 35_000, intervals: [1000]}).toBe(false);
  } finally {
    await db.end();
  }
}
// Wiki entities and the portal search share the 30/minute WikiSearch policy.
export async function waitForWikiBudget(target, needed=1, connectionString) {
  const path = new URL(target, 'https://localhost').pathname;
  if (!/^\/(?:pl\/|en\/)?(?:wiki(?:\/|$)|search$)/.test(path)) return;
  const db = pool(connectionString);
  try {
    await expect.poll(async () => {
      const result = await db.query(
        "SELECT COALESCE(max(count),0) AS used FROM web_rate_limits WHERE limiter_name='wiki-search' AND window_start=date_trunc('minute',clock_timestamp())"
      );
      return Number(result.rows[0].used);
    }, {timeout: 65_000, intervals: [1000]}).toBeLessThanOrEqual(30 - needed);
  } finally {
    await db.end();
  }
}
function loginBuckets(email) {
 return ['127.0.0.1', '::1', '::ffff:127.0.0.1'].map(source => {
   const hash = crypto.createHash('sha256');
   for (const value of ['identity-login', email.trim().toLowerCase(), source]) {
     const length = Buffer.alloc(8);
     length.writeBigUInt64BE(BigInt(Buffer.byteLength(value)));
     hash.update(length).update(value);
   }
   return hash.digest();
 });
}

// The local trusted proxy gives independent test clients their own source budgets.
export function isolatedClientSourceHeaders() {
  const suffix = crypto.randomBytes(10).toString('hex').match(/.{4}/g).join(':');
  return { 'x-forwarded-for': `2001:db8:0:${suffix}` };
}

// Read the same policy declarations the portal compiles into NamedPolicy.
const ratePolicies = readFileSync(new URL('../crates/web/src/ratelimit.rs', import.meta.url), 'utf8');
const ratePolicyWindows = new Map(
  [...ratePolicies.matchAll(/^\s*\w+, "([a-z0-9-]+)", \d+, (\d+), \w+;$/gm)]
    .map(([, name, seconds]) => [name, Number(seconds)]),
);

export function ratePolicyWindow(name) {
  const seconds = ratePolicyWindows.get(name);
  if (seconds === undefined) throw new Error(`Unknown rate-limit policy: ${name}`);
  return seconds;
}

export async function waitForRateWindow(windowSeconds, headroomSeconds) {
  const db = pool();
  try {
    await expect.poll(async () => {
      const { rows: [row] } = await db.query(
        'SELECT ($1::int - mod(extract(epoch FROM clock_timestamp()), $1::int))::float8 AS remaining',
        [windowSeconds],
      );
      return row.remaining;
    }, { timeout: (headroomSeconds + 2) * 1000, intervals: [250] }).toBeGreaterThan(headroomSeconds);
  } finally {
    await db.end();
  }
}

export async function waitForLoginBudget(needed=1,databaseURL,email) {
 const db=pool(databaseURL);
 try {
  if(needed>=6) await expect.poll(async()=>Number((await db.query("SELECT extract(second FROM clock_timestamp()) AS second")).rows[0].second),{timeout:65000,intervals:[1000]}).toBeLessThan(50);
  const buckets = email ? loginBuckets(email) : [];
  await expect.poll(async () => (await db.query(
    `SELECT NOT EXISTS (
       SELECT 1 FROM web_rate_limits
       WHERE window_start=date_trunc('minute',clock_timestamp())
         AND ((limiter_name='identity-login-source' AND count > COALESCE(limit_threshold,20)-$1)
           OR (limiter_name='identity-login' AND key_hash=ANY($2::bytea[])
               AND count >= COALESCE(limit_threshold,5)))
     ) AS ready`, [needed, buckets],
  )).rows[0].ready, {timeout:65000,intervals:[1000]}).toBe(true);
 } finally {await db.end();}
}
export async function login(page,lang,account,databaseURL) {
 await logout(page,lang);
 await page.goto(`/${lang}/login`);
 await waitForLoginBudget(1,databaseURL,account.email);
 await submit(page,'main form',{email:account.email,password:account.password});
}


// Read the token from the same confirmation form a browser uses for downloads.
export async function exportOptions(page, lang) {
 const target=`/${lang}/account/privacy/export`;
 const confirmation=await page.goto(target);
 expect(confirmation.status()).toBe(200);
 expect(confirmation.headers()['content-security-policy']?.split(';').map(directive=>directive.trim()))
  .toContain("frame-ancestors 'none'");
 const csrf=await page.locator('main form[method=post] [name=_csrf]').inputValue();
 return {form:{_csrf:csrf},headers:{origin:new URL(page.url()).origin},maxRedirects:0};
}
