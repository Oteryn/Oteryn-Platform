// TEST SUPPORT ONLY. Synthetic Game closure and roster producer, never imported by Rust.
// Exact source fixture bytes remain in identity/termination/fixtures with SOURCE.md.
import fs from 'node:fs';
import crypto from 'node:crypto';
import https from 'node:https';
import http from 'node:http';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
const fixturePath=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'../crates/identity/src/termination/fixtures/closure.json');
const fixtureBytes=fs.readFileSync(fixturePath);
const hash=bytes=>crypto.createHash('sha256').update(bytes).digest('hex');
if(hash(fixtureBytes)!=='22ea70a219875c97d988cd5bf1a74303eb772ef2027dd89b7e22a345033c2f19')throw new Error('Pinned closure fixture changed');
const vectors=JSON.parse(fixtureBytes).vectors;
for(const vector of vectors)if(hash(vector.wire)!==vector.sha256)throw new Error('Pinned fixture wire hash mismatch');
const template=name=>JSON.parse(vectors.find(v=>v.name===name).wire);
export const characterSourceAuthority='oteryn:character-authority:primary';
export function createGameClosureProducer({baseURL,ca,character,portfolio,authority=characterSourceAuthority,controlPort=18777}) {
 if(!['127.0.0.1','localhost'].includes(new URL(baseURL).hostname))throw new Error('Test Game producer requires loopback');
 const keys=crypto.generateKeyPairSync('ed25519');
 const publicKeyHex=keys.publicKey.export({type:'spki',format:'der'}).subarray(-32).toString('hex');
 const keyId='local-closure-fixture';
 const operations=new Map(),accounts=new Map(),faults=new Map();
 let stopped=false,busy=false,timer;
 // Closure publications are authenticated by the Character mTLS identity alone
 // (termination/README.md). The wrong_identity fault presents the LCFA publisher
 // certificate instead, which the Character command guard must refuse.
 const request=(route,body,identity=character,publication=false,account)=>new Promise((resolve,reject)=>{
  const raw=typeof body==='string'?body:JSON.stringify(body);
  const headers={'content-type':'application/json','content-length':Buffer.byteLength(raw)};
  if(publication&&faults.get(account)==='wrong_identity')identity=portfolio;
  const req=https.request(new URL(route,baseURL),{method:'POST',headers,ca,cert:identity.cert,key:identity.key,minVersion:'TLSv1.3',maxVersion:'TLSv1.3',ALPNProtocols:['http/1.1'],timeout:3000},res=>{let result='';res.on('data',part=>{result+=part;});res.on('end',()=>resolve({status:res.statusCode,raw:result}));});
  req.on('error',reject);req.on('timeout',()=>req.destroy(new Error('Game fixture exchange timeout')));req.end(raw);
 });
 const prefix='/internal/v1/game-auth';
 const seconds=()=>Math.floor(Date.now()/1000);
 const nextRevision=revision=>String(BigInt(revision??0)+1n);
 function rosterSnapshot(account, previous, characters, now) {
  const revision=nextRevision(previous?.revision);
  return {revision,characters,published:false,raw:JSON.stringify({
   contract_version:1,operation:'PublishAccountCharactersV1',source_authority:authority,
   account_id:account,projection_epoch:'3',projection_revision:revision,source_observed_at:String(now),characters,
  })};
 }
 async function readLifecycle(intent) {
  const response=await request(`${prefix}/account-closure/lifecycle/read`,{contract_version:2,operation:'ReadAccountClosureLifecycleV1',source_authority:authority,account_id:intent.account_id,termination_id:intent.termination_id,recovery_generation:'3',audience:'OTERYN_PLATFORM_CHARACTER_AUTHORITY'});
  if(response.status!==200||Buffer.byteLength(response.raw)>2048)return;
  const lifecycle=JSON.parse(response.raw);
  const fields=['contract_version','operation','source_authority','account_id','termination_id','lifecycle_generation','source_revision','phase','financial_obligations_clear','recovery_generation','observed_at','valid_until'];
  if(Object.keys(lifecycle).join(',')!==fields.join(',')||JSON.stringify(lifecycle)!==response.raw||/[\s\\]/.test(response.raw)||lifecycle.contract_version!==2||lifecycle.operation!=='ReadAccountClosureLifecycleV1')return;
  for(const key of ['lifecycle_generation','source_revision','recovery_generation','observed_at','valid_until'])if(typeof lifecycle[key]!=='string'||! /^[1-9][0-9]*$/.test(lifecycle[key])||BigInt(lifecycle[key])>18446744073709551615n)return;
  if(BigInt(lifecycle.valid_until)>9223372036854775807n||BigInt(lifecycle.valid_until)<=BigInt(lifecycle.observed_at))return;
  const now=seconds();
  if(lifecycle.source_authority!=='OTERYN_PLATFORM_CHARACTER_AUTHORITY'||lifecycle.account_id!==intent.account_id||lifecycle.termination_id!==intent.termination_id||lifecycle.recovery_generation!=='3'||!['CLOSE','CANCEL','FINALIZE'].includes(lifecycle.phase)||Number(lifecycle.observed_at)>now||Number(lifecycle.valid_until)<=now||Number(lifecycle.valid_until)-Number(lifecycle.observed_at)>5||typeof lifecycle.financial_obligations_clear!=='boolean')return;
  return lifecycle;
 }
 async function decide(raw) {
  const intent=JSON.parse(raw);
  if(!['CloseAccount','ResolveAccountClosure'].includes(intent.command)||intent.expected_recovery_generation!=='3')return;
  if(operations.has(intent.operation_id)){if(operations.get(intent.operation_id).intent!==raw)throw new Error('Immutable intent conflict');return;}
  const account=intent.account_id;
  if(faults.get(account)==='hold')return;

  const state=accounts.get(account)??{}, previous=state.closure;
  const lifecycle=await readLifecycle(intent);
  const phase=intent.command==='CloseAccount'?'CLOSE':intent.decision;
  const generation=BigInt(intent.lifecycle_generation);
  const now=seconds();
  let rejection;
  // A fresh observation for this termination or a locally committed newer
  // decision proves supersession. An unavailable lifecycle read alone cannot.
  if((lifecycle&&BigInt(lifecycle.lifecycle_generation)>generation)||
     (previous&&previous.generation>generation)){
   rejection='CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION';
  }else{
   if(!lifecycle||lifecycle.lifecycle_generation!==intent.lifecycle_generation||lifecycle.phase!==phase)return;
   if(now>Number(intent.expires_at_source))rejection='CHAR_CMD_INTENT_EXPIRED';
   else if(phase!=='CANCEL'&&(!lifecycle.financial_obligations_clear||now<Number(intent.scheduled_for)))return;
  }

  const receipt=template('closed_receipt');
  Object.assign(receipt,{source_authority:authority,command:intent.command,operation_id:intent.operation_id,recovery_generation:'3',decided_at:String(now)});
  if(rejection){
   Object.assign(receipt,{outcome:'REJECTED',result_code:rejection,result_data:null});
  }else{
   // Closure snapshots must be published in consecutive order even when
   // multiple decisions become ready in one pull. LCFA has its own revision.
   if(previous&&!previous.published)return;
   const detached=previous?.state==='CLOSED_DETACHED';
   const matchingClose=detached&&previous.termination===intent.termination_id&&
    previous.generation+1n===generation&&previous.operationId===intent.close_operation_id;
   if((detached&&!matchingClose)||(phase==='FINALIZE'&&!matchingClose))return;

   const roster=state.roster?.characters??[];
   const manifest=phase==='CLOSE'?roster:matchingClose?previous.detached:[];
   const characters=phase==='CANCEL'?(matchingClose?manifest:roster):[];
   const nextRoster=rosterSnapshot(account,state.roster,characters,now);
   const closureState=phase==='CLOSE'?'CLOSED_DETACHED':phase==='CANCEL'?'CANCELLED':'FINALIZED';
   const result=receipt.result_data;
   Object.assign(result,{
    account_id:account,termination_id:intent.termination_id,lifecycle_generation:intent.lifecycle_generation,
    closure_state:closureState,detached_characters:String(manifest.length),
    manifest_sha256:hash(JSON.stringify(manifest.map(character=>character.character_id))),
    projection_epoch:'3',projection_revision:nextRoster.revision,
   });
   delete result.proof_sha256;result.proof_sha256=hash(JSON.stringify(result));
   const projection=template('closure_projection'),closureRevision=nextRevision(previous?.revision);
   Object.assign(projection,{source_authority:authority,account_id:account,projection_revision:closureRevision,source_observed_at:String(now)});
   Object.assign(projection.closures[0],{
    termination_id:intent.termination_id,operation_id:intent.operation_id,
    lifecycle_generation:intent.lifecycle_generation,closure_state:closureState,
    receipt_digest:hash(JSON.stringify(receipt)),proof_sha256:result.proof_sha256,
   });
   state.closure={
    termination:intent.termination_id,generation,operationId:intent.operation_id,
    state:closureState,detached:phase==='CLOSE'?manifest:[],revision:closureRevision,
    projection:JSON.stringify(projection),published:false,
   };
   state.roster=nextRoster;
   accounts.set(account,state);
  }
  operations.set(intent.operation_id,{intent:raw,receipt:JSON.stringify(receipt),account});
 }
 async function tick(){
  if(stopped||busy)return;busy=true;
  try {
   const pending=await request(`${prefix}/character-commands/pending`,{contract_version:1,operation:'ListPendingCharacterCommandsV1',source_authority:authority,after_source_revision:'0',after_operation_id:'00000000-0000-0000-0000-000000000000',max_entries:32});
   if(pending.status!==200)return;
   for(const entry of JSON.parse(pending.raw).pending){const read=await request(`${prefix}/character-commands/read`,{contract_version:1,operation:'ReadCharacterCommandIntentV1',source_authority:authority,issuer_authority:'OTERYN_PLATFORM_CHARACTER_AUTHORITY',command:entry.command,operation_id:entry.operation_id});if(read.status===200)await decide(read.raw);}
   let complete=true;
   for(const operation of operations.values()) {
    if(faults.get(operation.account)==='hold'){complete=false;continue;}
    const receipt=await request(`${prefix}/character-commands/receipt`,operation.receipt,character,true,operation.account);
    if(receipt.status!==200){complete=false;continue;}
    if(!operation.duplicateChecked){const replay=await request(`${prefix}/character-commands/receipt`,operation.receipt,character,true,operation.account);if(replay.status!==200)throw new Error('Receipt replay refused');operation.duplicateChecked=true;}
   }
   const acceptedRosters=[];
   for(const [account,{closure,roster}] of accounts) {
    if(closure){
     if(faults.get(account)==='hold'){complete=false;continue;}
     const projection=await request(`${prefix}/account-closure`,closure.projection,character,true,account);
     if(projection.status===200)closure.published=true;
     else complete=false;
     if(faults.get(account)==='missing_lcfa'){complete=false;continue;}
    }
    const snapshot=await request(`${prefix}/native-account-characters`,roster.raw,portfolio);
    if(snapshot.status===200&&JSON.parse(snapshot.raw).result==='accepted')acceptedRosters.push(roster);
    else complete=false;
   }
   if(complete&&accounts.size){
    const now=String(seconds());
    const watermark=await request(`${prefix}/native-account-characters/watermark`,{contract_version:1,operation:'PublishProjectionWatermarkV1',source_authority:authority,projection_epoch:'3',complete_through:now,observed_at:now},portfolio);
    if(watermark.status===200){
     for(const roster of acceptedRosters)roster.published=true;
     await request(`${prefix}/account-closure/watermark`,{contract_version:2,operation:'PublishProjectionWatermarkV1',source_authority:authority,family:'account_closure',projection_epoch:'3',complete_through:now,observed_at:now},character,true);
    }
   }
  }catch(error){if(!stopped&&error.code!=='ECONNREFUSED')console.error('Local Game fixture exchange:',error.code||error.message);}finally{busy=false;}
 }
 const control=http.createServer((req,res)=>{
  if(req.method==='GET'&&req.url==='/fixtures/account-deletion/closure.json'){res.setHeader('content-type','application/json');res.end(fixtureBytes);return;}
  if(req.method==='POST'&&req.url==='/fault'){let body='';req.on('data',part=>{body+=part;if(body.length>512)req.destroy();});req.on('end',()=>{try{const input=JSON.parse(body);if(!['wrong_identity','missing_lcfa','hold','valid'].includes(input.mode))throw new Error('mode');faults.set(input.account_id,input.mode);res.end('{}');}catch{res.writeHead(400);res.end();}});return;}
  if(req.method==='POST'&&req.url==='/portfolio'){
   let body='';
   req.on('data',part=>{body+=part;if(body.length>512)req.destroy();});
   req.on('end',async()=>{
    let input;
    try{input=JSON.parse(body);}catch{res.writeHead(400).end();return;}
    const uuid=/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
    if(!input||!['account_id','character_id','world_id'].every(key=>uuid.test(input[key]))){
     res.writeHead(400).end();return;
    }
    try{
     await publishCharacter(input);
     res.setHeader('content-type','application/json');
     res.end(JSON.stringify({name:fixtureName(input.character_id)}));
    }catch{res.writeHead(503).end();}
   });
   return;
  }
  if(req.method==='GET'&&req.url==='/health'){res.end('ok');return;}
  res.writeHead(404);res.end();
 });
 // Publishes a synthetic character in the account's LCFA portfolio and waits for one
 // complete exchange, so the portal holds a fresh snapshot and watermark for it.
 const fixtureName=characterId=>`Fixture ${characterId.slice(-12)}`;
 async function publishCharacter({account_id,character_id,world_id}) {
  const deadline=Date.now()+20000;
  // Let the in-flight exchange finish before replacing its roster. The
  // watermark may only cover snapshots actually sent in that exchange.
  while(busy&&Date.now()<deadline)await new Promise(resolve=>setTimeout(resolve,100));
  if(busy)throw new Error('LCFA portfolio exchange busy');
  const state=accounts.get(account_id)??{};
  if(state.closure?.state==='CLOSED_DETACHED'||state.closure?.state==='FINALIZED'){
   throw new Error('Cannot publish a character for a detached account');
  }
  const entry={character_id,world_id,name:fixtureName(character_id),availability:'AVAILABLE'};
  const characters=[...(state.roster?.characters??[]).filter(character=>character.character_id!==character_id),entry]
   .sort((a,b)=>a.character_id<b.character_id?-1:1);
  const roster=rosterSnapshot(account_id,state.roster,characters,seconds());
  state.roster=roster;
  accounts.set(account_id,state);
  while(!roster.published&&state.roster===roster&&Date.now()<deadline){
   if(!busy)await tick();
   if(!roster.published)await new Promise(resolve=>setTimeout(resolve,100));
  }
  if(!roster.published)throw new Error('LCFA portfolio publication refused');
 }
 return {publicKeyHex,keyId,publishCharacter,controlURL:`http://127.0.0.1:${controlPort}`,async start(){await new Promise(resolve=>control.listen(controlPort,'127.0.0.1',resolve));timer=setInterval(tick,5000);await tick();},async stop(){stopped=true;clearInterval(timer);await new Promise(resolve=>control.close(resolve));}};
}
