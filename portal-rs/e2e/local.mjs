// Disposable local services. Run only against a dedicated local PostgreSQL instance.
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import crypto from 'node:crypto';
import https from 'node:https';
import http from 'node:http';
import dns from 'node:dns';
import { mailSinkOptions } from './support/mail-sink.mjs';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import pg from 'pg';
import { SMTPServer } from 'smtp-server';
import {prepareAdminControl} from './support/admin-control-fixture.mjs';
import { startLocalOutbox } from './support/local-outbox.mjs';
import { leagueProducer } from './league-producer.mjs';
import {prepareBazaar,startBazaarProducer} from './support/bazaar-game.mjs';
import {createGameClosureProducer,characterSourceAuthority} from './game-closure-producer.mjs';
import { prepareGameApi } from './gameapi-stack.mjs';
import { allocateDisposableDatabase } from './support/harness-database.mjs';
import { localPostgresUrl, withoutPostgresDefaults } from './postgres-url.mjs';
dns.setDefaultResultOrder('ipv4first');
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'..');
const scratch=process.env.PORTAL_E2E_SCRATCH || fs.mkdtempSync(path.join(os.tmpdir(),'portal-e2e-'));
fs.mkdirSync(scratch,{recursive:true,mode:0o700});
const rawAdminURL=process.env.PORTAL_E2E_ADMIN_DATABASE_URL;
if(!rawAdminURL) throw new Error('Set PORTAL_E2E_ADMIN_DATABASE_URL to a throwaway local PostgreSQL administrator URL');
const adminURL=localPostgresUrl(rawAdminURL);
const dbName=`portal_e2e_${crypto.randomBytes(6).toString('hex')}`;
const testName=`${dbName}_tests`;
const cleanup=[];
const startup=new AbortController();
const {signal}=startup;
let started=false;
let closing=false;
async function close(code=0) {
 if(closing)return;
 closing=true;
 for(const release of cleanup.reverse()) {
  try {
   await release();
  } catch (error) {
   console.error('Local E2E cleanup failed:',error.code??error.name);
   code=1;
  }
 }
 process.exit(code);
}
function requestClose() {
 if(started)void close();
 else startup.abort();
}
process.on('SIGINT',requestClose);
process.on('SIGTERM',requestClose);

async function start() {
 const queryName=`${dbName}_queries`;
 const nativePanelOffPort=18083;
 const nativePanelOffProxyPort=18448;
 const queryPort=18084;
 const queryProxyPort=18450;
 const databases=new Map();
 for(const name of [dbName,testName,queryName]){
  const {url,release}=await allocateDisposableDatabase(adminURL,name,{signal});
  cleanup.push(release);
  databases.set(name,url.href);
 }
 signal.throwIfAborted();
 const databaseURL=name=>databases.get(name);
 const env=withoutPostgresDefaults(process.env);
 env.PORTAL_E2E_MATRIX_PROFILE='local';
 env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY ||= 'smtp';
 const implicitSmtp=env.OTERYN_SMTP_TLS_MODE==='implicit';
 if(implicitSmtp) env.OTERYN_SMTP_PORT ??= '18465';
 function walk(directory){return fs.readdirSync(directory,{withFileTypes:true}).flatMap(e=>e.isDirectory()?walk(path.join(directory,e.name)):[path.join(directory,e.name)]);}
 for(const file of [...walk(path.join(root,'crates')),...walk(path.join(root,'bin'))].filter(p=>p.endsWith('.rs'))){
  for(const [,key] of fs.readFileSync(file,'utf8').matchAll(/"([A-Z][A-Z0-9_]+_ENABLED)"/g)) env[key]='true';
 }
 // Restore notice and Store delivery are mutually exclusive at startup (game_routes::validate_store_restore); keep delivery on.
 env.PORTAL_GAME_RESTORE_NOTICE_ENABLED='false';
 // The catalogue push needs publisher settings and refuses startup next to the pinned catalogue file used here.
 env.OTERYN_WORLD_CATALOG_PUSH_ENABLED='false';
 // Name-lock rename needs character services and signed staff control before startup.
 env.OTERYN_CHARACTER_NAMELOCK_RENAME_ENABLED=process.env.OTERYN_CHARACTER_NAMELOCK_RENAME_ENABLED ?? 'false';
 // Turnstile needs real site and secret keys and has its own profile (account-flows/start.sh).
 env.OTERYN_TURNSTILE_ENABLED='false';
 // The default browser suite exercises legacy coin routes with the legacy Game
 // Bazaar peer. The dedicated wallet and Bazaar flows opt into the newer modes.
 env.OTERYN_COIN_MATURITY_ENABLED=process.env.OTERYN_COIN_MATURITY_ENABLED ?? 'false';
 env.OTERYN_COIN_OP_AUTH_ENABLED=process.env.OTERYN_COIN_OP_AUTH_ENABLED ?? 'false';
 // The Game-data and outbox profiles exercise the qualified service exchange.
 env.OTERYN_CHARACTER_SERVICES_ENABLED=process.env.OTERYN_CHARACTER_SERVICES_ENABLED ?? 'false';
 env.PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY=process.env.PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY || 'g9.browser.fixture';
 for(const key of ['OTERYN_ACCOUNT_LOGIN','OTERYN_ACCOUNT_MFA','OTERYN_ACCOUNT_PASSKEYS','OTERYN_ACCOUNT_PASSWORD_RESET','OTERYN_ACCOUNT_SESSIONS','OTERYN_ACCOUNT_CREDENTIALS','OTERYN_ACCOUNT_EMAIL_CHANGE','OTERYN_ACCOUNT_RECOVERY_KEYS','OTERYN_ADMIN_PANEL','OTERYN_ADMIN_CONSOLE','OTERYN_ADMIN_PLAYERS','OTERYN_ADMIN_PLAYER_CHARACTERS','OTERYN_ADMIN_COMMERCE','OTERYN_ADMIN_CONTROL','OTERYN_WORLD_ADMIN','OTERYN_BAZAAR_MODERATION','OTERYN_BAZAAR_PROFILES','OTERYN_BAZAAR_PROMOTIONS','OTERYN_SUPPORT_TICKETS','OTERYN_PLAYERDATA_HUNTS_READ','OTERYN_PLAYERDATA_PLACES_AGGREGATE']) env[key]='true';
 // The loopback-only HTTPS proxy forwards synthetic client addresses in quota tests.
 env.TRUSTED_PROXIES='127.0.0.1';
 // The disposable authz probes distinguish a matched refusal from the global fallback.
 env.PORTAL_E2E_ROUTE_REPORT ||= path.join(scratch, 'public-routes.json');
 env.OTERYN_METRICS_TOKEN ||= crypto.randomBytes(32).toString('hex');


 // Focused panel cases also qualify the flag-off deployment.
 for(const flag of ['OTERYN_ADMIN_CONSOLE','OTERYN_ACCOUNT_CREDENTIALS','PORTAL_ACCOUNT_TERMINATION_ENABLED'])
  env[flag]=process.env[flag] ?? 'true';
 Object.assign(env,{
  OTERYN_SHOP_TEST_PAYMENT_KEY:crypto.randomBytes(32).toString('hex'),OTERYN_SHOP_TOP_UP_PACKAGES:JSON.stringify([{key:'e2e-coins',coins:1234,minor_units:250,currency:'PLN'}]),
  OTERYN_ADMIN_ANALYTICS_INGEST:'true',OTERYN_ADMIN_ANALYTICS_PRESENT:'true',OTERYN_ADMIN_ANALYTICS_AUTHORITY:'e2e-local',OTERYN_ADMIN_ANALYTICS_PRIVACY:'e2e-local',
  OTERYN_ENV:'testing',APP_ENV:'testing',PANEL_PREMIUM_PAYMENTS:'true',OTERYN_BIND:'127.0.0.1:18080',OTERYN_PUBLIC_ORIGIN:'https://localhost:18443',OTERYN_ADMIN_HOST:'localhost:18443',
  OTERYN_DATABASE_URL:databaseURL(dbName),PORTAL_E2E_DATABASE_URL:databaseURL(dbName),PORTAL_TEST_DATABASE_URL:databaseURL(testName),
  OTERYN_SMTP_HOST:'localhost',OTERYN_SMTP_USERNAME:'local',OTERYN_SMTP_PASSWORD:crypto.randomBytes(24).toString('hex'),OTERYN_MAIL_FROM:'portal@local.test',OTERYN_SMTP_FROM:'portal@local.test',
  OTERYN_WEBAUTHN_RP_ID:'localhost',OTERYN_MFA_KEY:crypto.randomBytes(32).toString('hex'),OTERYN_RESET_DELIVERY_KEY:crypto.randomBytes(32).toString('hex'),
  OTERYN_NOTIFY_UNSUBSCRIBE_KEY:crypto.randomBytes(32).toString('hex'),OTERYN_NOTIFY_UNSUBSCRIBE_URL:'https://localhost:18443/en/unsubscribe',
  OTERYN_ACTIVE_CHARACTER_LIMIT:'10',OTERYN_TOTAL_CHARACTER_LIMIT:'20',OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY:characterSourceAuthority,PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY:characterSourceAuthority,OTERYN_LCFA_SOURCE_AUTHORITY:characterSourceAuthority,OTERYN_ACCOUNT_CHARACTERS_AUTHORITY:characterSourceAuthority,
  PORTAL_PUBLIC_PROJECTIONS_AUTHORITY:'e2e-local',PORTAL_PUBLIC_PROJECTIONS_SAN:'e2e-local',PORTAL_WORLD_DAILY_WORLDS:'019b0760-0000-7000-8000-000000000001',PORTAL_ATLAS_DELIVERY_ENABLED:'1',PORTAL_WORLD_ENABLED:'1',
  OTERYN_ATLAS_DIRECTORY:path.join(scratch,'atlas'),SSL_CERT_FILE:path.join(scratch,'ca.pem'),
 });
 const splitStaffOrigin = process.env.PORTAL_E2E_SPLIT_STAFF_ORIGIN === '1';
 if(splitStaffOrigin) env.OTERYN_ADMIN_HOST='127.0.0.1:443';
 const nativeDeviceClient = '019b0760-0000-7000-8000-000000000002';
 Object.assign(env,{
  PORTAL_E2E_NATIVE_DEVICE_CLIENT:nativeDeviceClient,
  PORTAL_E2E_NATIVE_DEVICE_ORIGIN:'https://localhost:18447',
  PORTAL_E2E_NATIVE_PANEL_OFF_ORIGIN:'https://localhost:18448',
 });
 {
  // The pinned lane producer still emits an unsupported negative compatibility candidate.
  // Never read raw Game content or fabricate a Today producer/catalogue.
  const catalogFile=process.env.PORTAL_E2E_CATALOG_FILE||path.join(scratch,'game-platform-catalog.json');
  if(!process.env.PORTAL_E2E_CATALOG_FILE){
   const generated=spawnSync('python3',[path.join(root,'e2e/support/catalog-producer.py'),'produce',path.join(root,'crates/world/tests/fixtures/catalog-669d5af5/unsupported-native-input.json'),catalogFile],{stdio:'ignore'});
   if(generated.status!==0)throw new Error('Pinned negative catalog fixture generation failed');
  }
  if(process.env.PORTAL_E2E_CATALOG_FILE&&!process.env.OTERYN_WORLD_CATALOG_SHA256)throw new Error('External artifact requires independently configured OTERYN_WORLD_CATALOG_SHA256');
  const catalog=JSON.parse(fs.readFileSync(catalogFile,'utf8'));
  Object.assign(env,{
   OTERYN_WORLD_CATALOG_FILE:catalogFile,
   OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED:'true',
   OTERYN_WORLD_CATALOG_SHA256:process.env.OTERYN_WORLD_CATALOG_SHA256||'4fe8ce4488c21396b588dc6b04179cde93c7a9b22b87427b6e4af3cda6e60d7d',
   OTERYN_WORLD_CATALOG_SOURCE_REVISION:process.env.OTERYN_WORLD_CATALOG_SOURCE_REVISION||catalog.source_revision,
   OTERYN_WORLD_CATALOG_AUTHORITY_EPOCH:process.env.OTERYN_WORLD_CATALOG_AUTHORITY_EPOCH||catalog.authority_epoch,
   OTERYN_WORLD_CATALOG_RULESET_ID:process.env.OTERYN_WORLD_CATALOG_RULESET_ID||catalog.ruleset_id,
   OTERYN_WORLD_CATALOG_PROFILE_ID:process.env.OTERYN_WORLD_CATALOG_PROFILE_ID||catalog.content_profile_id,
   OTERYN_WORLD_CATALOG_SNAPSHOT_ID:process.env.OTERYN_WORLD_CATALOG_SNAPSHOT_ID||catalog.snapshot_id,
  });
  // A URL may be exercised against the same independently pinned negative fixture.
  // The server must remain ready while bounded background transport is pending.
  if(process.env.OTERYN_WORLD_CATALOG_URL){delete env.OTERYN_WORLD_CATALOG_FILE;env.OTERYN_WORLD_CATALOG_URL=process.env.OTERYN_WORLD_CATALOG_URL;}
 }
 // Disposable test-provider material enables staff reconciliation without live payments.
 env.OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE=path.join(scratch,'commerce-test-provider.key');
 fs.writeFileSync(env.OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE,crypto.randomBytes(32),{mode:0o600});
 // The host page needs its own signing seed and the host's receipt key; no host answers here.
 const hostKeyFrom=String(Math.floor(Date.now()/1000)-60);
 const hostKeyUntil=String(Math.floor(Date.now()/1000)+86400);
 Object.assign(env,{
  OTERYN_ADMIN_HOST_LIFECYCLE_HOST_ID:'E2EHOST1',
  OTERYN_ADMIN_HOST_LIFECYCLE_NODE_ID:'E2ENODE1',
  OTERYN_ADMIN_HOST_LIFECYCLE_RELAY_SAN:'game-host-relay.e2e.oteryn.internal',
  OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_FILE:path.join(scratch,'host-ops.seed'),
  OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_ID:'e2e-host-ops-1',
  OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_BEFORE:hostKeyFrom,
  OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_AFTER:hostKeyUntil,
  OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_PUBLIC_KEY:crypto.generateKeyPairSync('ed25519').publicKey.export({format:'jwk'}).x,
  OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_ID:'e2e-host-receipt-1',
  OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_BEFORE:hostKeyFrom,
  OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_AFTER:hostKeyUntil,
 });
 fs.writeFileSync(env.OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_FILE,crypto.randomBytes(32),{mode:0o600});
 // The browser image and local checkouts can be read-only. Keep generated
 // sprites alongside a private copy of the assets served by this launch.
 const staticDir=fs.mkdtempSync(path.resolve(scratch,'static-'));
 cleanup.push(()=>fs.rmSync(staticDir,{recursive:true,force:true}));
 fs.cpSync(fs.realpathSync(path.join(root,'static')),staticDir,{recursive:true});
 env.OTERYN_STATIC_DIR=staticDir;
 // Only the annotation scenarios activate this map. The cold viewer remains unpublished.
 fs.cpSync(path.join(root,'test-support','staging-atlas'),env.OTERYN_ATLAS_DIRECTORY,{recursive:true});
 function command(program,args,options={}){const result=spawnSync(program,args,{cwd:root,env,stdio:'inherit',...options});if(result.status!==0)throw new Error(`${program} failed`);}
 function startupCommand(program,args,options={}){
  signal.throwIfAborted();
  return new Promise((resolve,reject)=>{
   const child=spawn(program,args,{cwd:root,env,stdio:'inherit',...options,signal});
   let error;
   child.on('error',failure=>{error=failure;});
   child.once('close',code=>{
    if(error)reject(error);
    else if(code!==0)reject(new Error(`${program} failed`));
    else resolve();
   });
  });
 }
 function openssl(args){command('openssl',args,{stdio:'ignore'});}
 openssl(['req','-x509','-newkey','rsa:2048','-nodes','-keyout',`${scratch}/ca-key.pem`,'-out',`${scratch}/ca.pem`,'-days','2','-subj','/CN=PortalLocalCA','-addext','basicConstraints=critical,CA:TRUE']);
 openssl(['req','-newkey','rsa:2048','-nodes','-keyout',`${scratch}/key.pem`,'-out',`${scratch}/leaf.csr`,'-subj','/CN=localhost']);
 fs.writeFileSync(`${scratch}/extensions`,'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n');
 openssl(['x509','-req','-in',`${scratch}/leaf.csr`,'-CA',`${scratch}/ca.pem`,'-CAkey',`${scratch}/ca-key.pem`,'-CAcreateserial','-out',`${scratch}/cert.pem`,'-days','2','-extfile',`${scratch}/extensions`]);
 Object.assign(env,{
  OTERYN_NATIVE_TLS_BIND:'127.0.0.1:18447',
  OTERYN_NATIVE_TLS_CERT_FILE:`${scratch}/cert.pem`,
  OTERYN_NATIVE_TLS_KEY_FILE:`${scratch}/key.pem`,
 });
 Object.assign(env,{
  OTERYN_INTERNAL_TLS_BIND:'127.0.0.1:18446',
  OTERYN_INTERNAL_TLS_CERT_FILE:`${scratch}/cert.pem`,
  OTERYN_INTERNAL_TLS_KEY_FILE:`${scratch}/key.pem`,
  OTERYN_INTERNAL_TLS_CLIENT_CA_FILE:`${scratch}/ca.pem`,
 });
 const internalOrigin=`https://${env.OTERYN_INTERNAL_TLS_BIND}`;
 Object.assign(env, prepareAdminControl(scratch, openssl, internalOrigin));
 const league=await leagueProducer({root,scratch,env,openssl,internalOrigin});
 cleanup.push(()=>league.close());
 signal.throwIfAborted();
 const bazaarConfig=prepareBazaar(env,scratch,internalOrigin);
 // Dedicated Character/portfolio certificates; neither is a browser identity.
 function gameCertificate(name, dnsName){
  openssl(['req','-newkey','rsa:2048','-nodes','-keyout',`${scratch}/${name}-key.pem`,'-out',`${scratch}/${name}.csr`,'-subj',`/CN=${name}`]);
  fs.writeFileSync(`${scratch}/${name}.ext`,'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\n'+(dnsName ? `subjectAltName=DNS:${dnsName}\n` : ''));
  openssl(['x509','-req','-in',`${scratch}/${name}.csr`,'-CA',`${scratch}/ca.pem`,'-CAkey',`${scratch}/ca-key.pem`,'-CAcreateserial','-out',`${scratch}/${name}.pem`,'-days','2','-extfile',`${scratch}/${name}.ext`]);
  return {cert:fs.readFileSync(`${scratch}/${name}.pem`),key:fs.readFileSync(`${scratch}/${name}-key.pem`)};
 }
 const commandIdentity='character-commands.e2e.oteryn.test';
 gameCertificate('character-commands', commandIdentity);
 // Exercise a qualified Platform export without claiming live Game enforcement.
 const revocationIdentity='security-revocation.e2e.oteryn.test';
 gameCertificate('security-revocation',revocationIdentity);
 env.PORTAL_SECURITY_REVOCATION_EXPORT_IDENTITY=revocationIdentity;
 const character=gameCertificate('closure-character'),portfolio=gameCertificate('closure-portfolio');
 const createPeer='panels-characters.e2e';
 gameCertificate('panel-character-commands',createPeer);
 gameCertificate('panel-public-projections',env.PORTAL_PUBLIC_PROJECTIONS_SAN);
 Object.assign(env,{
  PORTAL_CHARACTER_COMMAND_IDENTITIES:JSON.stringify({[commandIdentity]:[],[createPeer]:[]}),
  PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY:characterSourceAuthority,
 });
 const gameProducer=createGameClosureProducer({baseURL:internalOrigin,ca:fs.readFileSync(`${scratch}/ca.pem`),character,portfolio});
 Object.assign(env,{
  PORTAL_ACCOUNT_CLOSURE_ENABLED:'true',PORTAL_ACCOUNT_CLOSURE_BASE_URL:internalOrigin,
  PORTAL_ACCOUNT_CLOSURE_CLIENT_CERT_SHA256:crypto.createHash('sha256').update(new crypto.X509Certificate(character.cert).raw).digest('hex'),
  PORTAL_ACCOUNT_CLOSURE_LCFA_CLIENT_CERT_SHA256:crypto.createHash('sha256').update(new crypto.X509Certificate(portfolio.cert).raw).digest('hex'),
  PORTAL_ACCOUNT_CLOSURE_KEY_ID:gameProducer.keyId,PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX:gameProducer.publicKeyHex,PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION:'3',PORTAL_ACCOUNT_CLOSURE_WORKER_INTERVAL_SECONDS:'1',
  PORTAL_E2E_GAME_CLOSURE_CONTROL_URL:gameProducer.controlURL,
 });
 // A prebuilt binary (PORTAL_E2E_BINARY, e.g. from a CI build job) skips the local build.
 let binary=process.env.PORTAL_E2E_BINARY;
 if(!binary){
  await startupCommand('cargo',['build','--locked','-p','oteryn-portal']);
  const metadata=spawnSync('cargo',['metadata','--locked','--no-deps','--format-version=1'],{cwd:root,env,encoding:'utf8'});
  if(metadata.status!==0)throw new Error('cargo metadata failed');
  binary=path.join(JSON.parse(metadata.stdout).target_directory,'debug','oteryn-portal');
 }
 binary=path.resolve(root,binary);
 env.PORTAL_E2E_BINARY=binary;
 env.PORTAL_E2E_QUERY_ORIGIN=`https://localhost:${queryProxyPort}`;
 env.PORTAL_E2E_QUERY_DATABASE_URL=databaseURL(queryName);
 const queryEnv={
  OTERYN_ENV:'testing',
  OTERYN_DATABASE_URL:env.PORTAL_E2E_QUERY_DATABASE_URL,
  OTERYN_STATIC_DIR:env.OTERYN_STATIC_DIR,
  PORTAL_WIKI_ENTITIES_ENABLED:'true',
  PORTAL_WORLD_ENABLED:'1',
  PORTAL_ATLAS_DELIVERY_ENABLED:'1',
  OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED:'false',
  OTERYN_BIND:`127.0.0.1:${queryPort}`,
  OTERYN_PUBLIC_ORIGIN:env.PORTAL_E2E_QUERY_ORIGIN,
  PORTAL_NATIVE_ADMISSION_BIND:'127.0.0.1:0',
 };

 env.PORTAL_OAUTH_CONFIG = process.env.PORTAL_OAUTH_CONFIG || JSON.stringify({
   enabled:true,clients:[{client_id:'e2e-local',redirect_uris:['https://localhost:18443/__oauth/callback']}],
 });
 const gatewayEnv=prepareGameApi(scratch,binary,env);
 if(!process.env.PORTAL_OAUTH_CONFIG){
  const oauth = JSON.parse(env.PORTAL_OAUTH_CONFIG);
  oauth.clients.push({client_id:nativeDeviceClient,redirect_uris:['http://127.0.0.1/callback']});
  env.PORTAL_OAUTH_CONFIG=JSON.stringify(oauth);
 }
 await startupCommand(binary,['migrate']);
 await startupCommand(binary,['install-legal-pages']);
 await startupCommand(binary,['migrate'],{env:queryEnv,stdio:'ignore'});
 await startupCommand(binary,['install-legal-pages'],{env:queryEnv,stdio:'ignore'});
 await startupCommand(binary,['seed','query-catalog','{}'],{env:queryEnv,stdio:'ignore'});
 // Platform-owned registry/allocation fixtures. The production runtime never mints
 // an escrow account or Game asset and never reads this test producer's journal.
 const browserSeed=new pg.Client({connectionString:databaseURL(dbName)});await browserSeed.connect();
 try {
  await browserSeed.query("INSERT INTO world_status(id,name) VALUES($1,'Local Bazaar World') ON CONFLICT(id) DO NOTHING",[bazaarConfig.world]);
  await browserSeed.query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'bazaar-escrow@local.test',now(),'non-loginable-fixture','active','en') ON CONFLICT(id) DO NOTHING",[bazaarConfig.escrow]);
  await browserSeed.query(`
    INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,translation_published_at,translation_source_updated_at)
    VALUES('browser-lantern-festival','Browser discussion bulletin','Seeded for the discussion crawl.',now(),
      'Biuletyn dyskusji przeglądarki','Wpis dla przeglądu dyskusji.',now(),now())
    ON CONFLICT(slug) DO NOTHING
  `);
  // Campaign activation has no product UI; enable its explicit database switch
  // only in this disposable qualification database (the deployment flag is also required).
  await browserSeed.query("UPDATE referral_campaign_settings SET enabled=true WHERE singleton");
 } finally {
  await browserSeed.end();
 }
 signal.throwIfAborted();
 const bazaarGame=startBazaarProducer({...bazaarConfig,async publishCharacter(character){
  await gameProducer.publishCharacter(character);
  // This disposable Game fixture represents an existing character. Its accepted
  // ownership baseline must accompany the mTLS portfolio for the player overview.
  const client=new pg.Client({connectionString:databaseURL(dbName)});
  await client.connect();
  try{
   const baseline=await client.query(
    `INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
       from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
     SELECT c.character_id,c.account_id,c.world_id,1,s.projection_revision::numeric,
            s.projection_revision::numeric,s.projection_epoch::numeric,3
     FROM account_characters c JOIN account_character_snapshots s USING(account_id)
     WHERE c.character_id=$1 AND c.account_id=$2 AND c.world_id=$3 AND NOT s.invalid
     ON CONFLICT(character_id) DO NOTHING`,
    [character.character_id,character.account_id,character.world_id],
   );
   if(baseline.rowCount!==1){
    const existing=await client.query(
     'SELECT 1 FROM pd_ownership_baselines WHERE character_id=$1 AND account_id=$2 AND world_id=$3',
     [character.character_id,character.account_id,character.world_id],
    );
    if(existing.rowCount!==1)throw new Error('Game fixture ownership baseline unavailable');
   }
  }finally{await client.end();}
 }});
 cleanup.push(()=>bazaarGame.close());
 const tls={key:fs.readFileSync(`${scratch}/key.pem`),cert:fs.readFileSync(`${scratch}/cert.pem`)};
 const messages=[];
 const mail={tls,username:env.OTERYN_SMTP_USERNAME,password:env.OTERYN_SMTP_PASSWORD,messages};
 const smtpPort=Number(env.OTERYN_SMTP_PORT ?? 587);
 const failed=error=>{
  if(closing)return;
  if(started){
   console.error(error.message);
   void close(1);
  }else if(!signal.aborted){
   startup.abort(error);
  }
 };
 function listen(server,port){
  server.on('error',failed);
  server.listen(port,'127.0.0.1');
  cleanup.push(()=>server.close());
 }
 if(implicitSmtp || smtpPort===587){
  listen(new SMTPServer(mailSinkOptions({...mail,secure:true})),implicitSmtp?smtpPort:465);
 }
 if(!implicitSmtp){
  listen(new SMTPServer(mailSinkOptions({...mail,secure:false})),smtpPort);
 }
 // A browser submission can spend seconds on proof of work between API probes.
 // Keep pooled Playwright connections open across that gap.
 function forward(req,res,port,headers=req.headers,localAddress='127.0.0.1'){
  const upstream=http.request({hostname:'127.0.0.1',port,path:req.url,method:req.method,localAddress,headers},response=>{res.writeHead(response.statusCode,response.headers);response.pipe(res);});
  upstream.on('error',()=>{res.writeHead(502);res.end();});req.pipe(upstream);
 }
 function proxyRequest(req,res,port=18080) {
  // Browser fixture controls invoke the producer, which makes the mTLS exchanges.
  if(req.url.startsWith('/__bazaar_game/')){
   void bazaarGame.control(req,res,req.url.slice('/__bazaar_game'.length));
   return;
  }
  // The disposable OAuth client accepts its real browser redirect without reflecting its query.
  if(req.method==='GET'&&(req.url==='/__oauth/callback'||req.url.startsWith('/__oauth/callback?'))){
   const params=new URL(req.url, 'https://localhost:18443').searchParams;
   const accepted=Boolean(params.get('state'))&&(Boolean(params.get('code'))!==Boolean(params.get('error')));
   res.writeHead(accepted?200:400,{
    'content-type':'text/plain; charset=utf-8',
    'cache-control':'no-store',
    'referrer-policy':'no-referrer',
   });
   res.end(accepted?'OAuth callback received.':'Invalid OAuth callback.');
   return;
  }
  if(req.url==='/__mail'){res.setHeader('content-type','application/json');res.end(JSON.stringify(messages));return;}
  // Select actual loopback peers for source-limit checks on the local auth routes.
  const {'x-portal-e2e-login-peer':loginPeer,'x-portal-e2e-invite-peer':invitePeer,...headers}=req.headers;
  let localAddress='127.0.0.1';
  if(req.method==='POST'){
   if(/^\/(?:pl\/|en\/)?login$/.test(req.url)&&['127.0.0.2','127.0.0.3'].includes(loginPeer)){
    localAddress=loginPeer;
   }else if(/^\/(?:admin\/staff-invites|(?:pl|en)\/staff-invite)$/.test(req.url.split('?',1)[0])
    && /^127\.0\.0\.(?:[2-9]\d|1\d{2}|2[0-4]\d)$/.test(invitePeer)){
    localAddress=invitePeer;
   }
  }
  forward(req,res,port,headers,localAddress);
 }
 // Playwright's API agent reuses idle sockets while the browser navigates.
 // Keep these disposable listeners open until the suite closes its contexts.
 const proxyTls={...tls,keepAliveTimeout:0};
 listen(https.createServer(proxyTls,proxyRequest),18443);
 listen(https.createServer(proxyTls,(req,res)=>proxyRequest(req,res,nativePanelOffPort)),nativePanelOffProxyPort);
 listen(https.createServer(proxyTls,(req,res)=>forward(req,res,queryPort)),queryProxyPort);
 function startService(role,instanceEnv,log){
  const fd=fs.openSync(path.join(scratch,`${log}.log`),'a',0o600);
  try{
   const child=spawn(binary,[role],{cwd:root,env:instanceEnv,stdio:['ignore',fd,fd]});
   const stopped=new Promise(resolve=>child.once('close',resolve));
   const stoppedEarly=()=>failed(new Error(`Local ${log} stopped. See its private log.`));
   child.once('error',stoppedEarly);
   // The authorization suite stops serve and worker with SIGINT and keeps this launcher.
   child.once('exit',code=>{if(!started||code!==0)stoppedEarly();});
   if(child.pid!==undefined)fs.writeFileSync(path.join(scratch,`${log}.pid`),String(child.pid));
   cleanup.push(async()=>{
    if(child.exitCode===null&&child.signalCode===null&&child.pid!==undefined)child.kill('SIGINT');
    await stopped;
   });
  }finally{fs.closeSync(fd);}
 }
 startService('serve',env,'serve');
 startService('worker',env,'worker');
 startService('gateway',gatewayEnv,'gateway');
 startService('serve',queryEnv,'query-serve');
 // Use the same data with the native panel and journal authority disabled in a separate portal.
 const nativePanelOffEnv={
  ...env,
  OTERYN_PANEL_NATIVE_DEVICES_ENABLED:'false',
  OTERYN_PANEL_STORE_ORDERS_ENABLED:'false',
  PORTAL_GAME_TICKETS_ENABLED:'false',
  PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY:'',
  PORTAL_PLAYERDATA_G9_INGEST_ENABLED:'false',
  PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED:'false',
  OTERYN_BIND:`127.0.0.1:${nativePanelOffPort}`,
  OTERYN_PUBLIC_ORIGIN:env.PORTAL_E2E_NATIVE_PANEL_OFF_ORIGIN,
  OTERYN_ADMIN_HOST:'localhost:18448',
  OTERYN_INTERNAL_TLS_BIND:'127.0.0.1:18449',
  PORTAL_NATIVE_ADMISSION_BIND:'127.0.0.1:18093',
  OTERYN_NATIVE_TLS_BIND:'',OTERYN_NATIVE_TLS_CERT_FILE:'',OTERYN_NATIVE_TLS_KEY_FILE:'',
 };
 delete nativePanelOffEnv.PORTAL_E2E_ROUTE_REPORT;
 startService('serve',nativePanelOffEnv,'native-panel-off');
 league.start();
 if(splitStaffOrigin) listen(https.createServer(proxyTls,proxyRequest),443);
 cleanup.push(()=>gameProducer.stop());
 await gameProducer.start();
 signal.throwIfAborted();
 const outbox = startLocalOutbox(scratch, binary);
 cleanup.push(()=>outbox.close());
 const stopOutbox=()=>void outbox.close();
 signal.addEventListener('abort',stopOutbox,{once:true});
 try {
  Object.assign(env,await outbox.ready);
 } finally {
  signal.removeEventListener('abort',stopOutbox);
 }
 signal.throwIfAborted();
 fs.writeFileSync(`${scratch}/env.json`,JSON.stringify(Object.fromEntries(Object.entries(env).filter(([key])=>(/^(OTERYN|PORTAL|GAME_AUTH|GATEWAY|PLAYERDATA|PRODUCTS)_/.test(key)&&key!=='PORTAL_E2E_ADMIN_DATABASE_URL')||['APP_ENV','SSL_CERT_FILE','PANEL_PREMIUM_PAYMENTS'].includes(key)))),{mode:0o600});
 console.log(`Services starting. Scratch: ${scratch}\nRun: node run.mjs ${scratch}/env.json test\nStop with Ctrl-C to stop services and drop the task databases.`);
 started=true;
}
try {
 await start();
} catch (error) {
 const interrupted=signal.reason?.name==='AbortError';
 if(!interrupted)console.error(error.message);
 await close(interrupted?0:1);
}
