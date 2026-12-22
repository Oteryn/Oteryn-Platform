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
 const operations=new Map(),accounts=new Map(),portfolios=new Map(),terminations=new Map(),faults=new Map();
 let stopped=false,busy=false,timer;
 // Closure publications are authenticated by the Character mTLS identity alone
 // (termination/README.md). The wrong_identity fault presents the LCFA publisher
 // certificate instead, which the Character command guard must refuse.
 const request=(route,body,identity=character,publication=false,account)=>new Promise((resolve,reject)=>{
  const raw=typeof body==='string'?body:JSON.stringify(body);
  const headers={'content-type':'application/json','content-length':Buffer.byteLength(raw)};
  if(publication&&faults.get(account)==='wrong_identity')identity=portfolio;
  const req=https.request(new URL(route,baseURL),{method:'POST',agent:false,headers,ca,cert:identity.cert,key:identity.key,minVersion:'TLSv1.3',maxVersion:'TLSv1.3',ALPNProtocols:['http/1.1'],timeout:3000},res=>{let result='';res.on('data',part=>{result+=part;});res.on('end',()=>resolve({status:res.statusCode,raw:result}));});
  req.on('error',reject);req.on('timeout',()=>req.destroy(new Error('Game fixture exchange timeout')));req.end(raw);
 });
 const prefix='/internal/v1/game-auth';
 function publishRoster(account,characters,observedAt){
  const revision=(portfolios.get(account)?.revision??0)+1;
  const raw=JSON.stringify({contract_version:1,operation:'PublishAccountCharactersV1',source_authority:authority,account_id:account,projection_epoch:'3',projection_revision:String(revision),source_observed_at:String(observedAt),characters:[...characters.values()].sort((a,b)=>a.character_id<b.character_id?-1:1)});
  const roster={revision,characters,raw,published:false};
  portfolios.set(account,roster);
  return roster;
 }
 async function decide(raw,changed) {
  const intent=JSON.parse(raw),now=Math.floor(Date.now()/1000);
  if(!['CloseAccount','ResolveAccountClosure'].includes(intent.command)||intent.expected_recovery_generation!=='3')return;
  if(operations.has(intent.operation_id)){if(operations.get(intent.operation_id).intent!==raw)throw new Error('Immutable intent conflict');return;}
  if(changed.has(intent.account_id)||faults.get(intent.account_id)==='hold')return;
  const lifecycleRead=await request(`${prefix}/account-closure/lifecycle/read`,{contract_version:2,operation:'ReadAccountClosureLifecycleV1',source_authority:authority,account_id:intent.account_id,termination_id:intent.termination_id,recovery_generation:'3',audience:'OTERYN_PLATFORM_CHARACTER_AUTHORITY'});
  if(lifecycleRead.status!==200)return;
  if(Buffer.byteLength(lifecycleRead.raw)>2048)return;
  const lifecycle=JSON.parse(lifecycleRead.raw),phase=intent.command==='CloseAccount'?'CLOSE':intent.decision;
  const fields=['contract_version','operation','source_authority','account_id','termination_id','lifecycle_generation','source_revision','phase','financial_obligations_clear','recovery_generation','observed_at','valid_until'];
  if(Object.keys(lifecycle).join(',')!==fields.join(',')||JSON.stringify(lifecycle)!==lifecycleRead.raw||/[\s\\]/.test(lifecycleRead.raw)||lifecycle.contract_version!==2||lifecycle.operation!=='ReadAccountClosureLifecycleV1')return;
  for(const key of ['lifecycle_generation','source_revision','recovery_generation','observed_at','valid_until'])if(typeof lifecycle[key]!=='string'||! /^[1-9][0-9]*$/.test(lifecycle[key])||BigInt(lifecycle[key])>18446744073709551615n)return;
  if(BigInt(lifecycle.valid_until)>9223372036854775807n||BigInt(lifecycle.valid_until)<=BigInt(lifecycle.observed_at))return;
  if(lifecycle.source_authority!=='OTERYN_PLATFORM_CHARACTER_AUTHORITY'||lifecycle.account_id!==intent.account_id||lifecycle.termination_id!==intent.termination_id||lifecycle.recovery_generation!=='3'||Number(lifecycle.observed_at)>Math.floor(Date.now()/1000)||Number(lifecycle.valid_until)<=Math.floor(Date.now()/1000)||Number(lifecycle.valid_until)-Number(lifecycle.observed_at)>5||typeof lifecycle.financial_obligations_clear!=='boolean')return;
  const previous=accounts.get(intent.account_id);
  const termination=terminations.get(intent.termination_id);
  const superseded=phase==='CLOSE'&&lifecycle.phase==='CANCEL'&&BigInt(lifecycle.lifecycle_generation)===BigInt(intent.lifecycle_generation)+1n;
  if(!superseded&&(lifecycle.lifecycle_generation!==intent.lifecycle_generation||lifecycle.phase!==phase||(phase!=='CANCEL'&&!lifecycle.financial_obligations_clear)))return;
  const detached=termination?.close;
  if(phase==='FINALIZE'&&!detached)return;
  if(phase!=='CLOSE'&&detached&&(detached.operation!==intent.close_operation_id||BigInt(detached.generation)+1n!==BigInt(intent.lifecycle_generation)))return;
  if(now<Number(intent.scheduled_for)&&phase!=='CANCEL'&&!superseded)return;
  const expired=now>Number(intent.expires_at_source);
  const receipt=template('closed_receipt');receipt.source_authority=authority;receipt.command=intent.command;receipt.operation_id=intent.operation_id;receipt.recovery_generation='3';receipt.decided_at=String(now);
  if(superseded||expired){
   receipt.outcome='REJECTED';
   receipt.result_code=superseded?'CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION':'CHAR_CMD_INTENT_EXPIRED';
   receipt.result_data=null;
  }else{
   const revision=(previous?.revision??0)+1;
   const state=phase==='CLOSE'?'CLOSED_DETACHED':phase==='CANCEL'?'CANCELLED':'FINALIZED';
   const currentRoster=portfolios.get(intent.account_id)?.characters??new Map();
   const savedRoster=phase==='CLOSE'?currentRoster:termination?.close?.characters;
   const characters=phase==='CANCEL'?(savedRoster??currentRoster):new Map();
   const roster=publishRoster(intent.account_id,characters,now);
   const result=receipt.result_data;Object.assign(result,{account_id:intent.account_id,termination_id:intent.termination_id,lifecycle_generation:intent.lifecycle_generation,closure_state:state,projection_epoch:'3',projection_revision:String(roster.revision),detached_characters:String(savedRoster?.size??0)});
   delete result.proof_sha256;result.proof_sha256=hash(JSON.stringify(result));
   const retained=JSON.stringify(receipt);
   const projection=template('closure_projection');Object.assign(projection,{source_authority:authority,account_id:intent.account_id,projection_revision:String(revision),source_observed_at:String(now)});
   Object.assign(projection.closures[0],{termination_id:intent.termination_id,operation_id:intent.operation_id,lifecycle_generation:intent.lifecycle_generation,closure_state:state,receipt_digest:hash(retained),proof_sha256:result.proof_sha256});
   accounts.set(intent.account_id,{revision,state,projection});
   changed.add(intent.account_id);
   terminations.set(intent.termination_id,{
    close:phase==='CLOSE'?{operation:intent.operation_id,generation:intent.lifecycle_generation,characters:savedRoster}:detached
   });
  }
  operations.set(intent.operation_id,{intent:raw,receipt:JSON.stringify(receipt),account:intent.account_id});
 }
 async function tick(){
  if(stopped||busy)return;busy=true;
  try {
   const pending=await request(`${prefix}/character-commands/pending`,{contract_version:1,operation:'ListPendingCharacterCommandsV1',source_authority:authority,after_source_revision:'0',after_operation_id:'00000000-0000-0000-0000-000000000000',max_entries:32});
   if(pending.status!==200)return;
   // Submit at most one projection revision per account in a single exchange.
   const changed=new Set();
   for(const entry of JSON.parse(pending.raw).pending){const read=await request(`${prefix}/character-commands/read`,{contract_version:1,operation:'ReadCharacterCommandIntentV1',source_authority:authority,issuer_authority:'OTERYN_PLATFORM_CHARACTER_AUTHORITY',command:entry.command,operation_id:entry.operation_id});if(read.status===200)await decide(read.raw,changed);}
   let complete=true;
   for(const operation of operations.values()) {
    if(faults.get(operation.account)==='hold'){complete=false;continue;}
    const receipt=await request(`${prefix}/character-commands/receipt`,operation.receipt,character,true,operation.account);
    if(receipt.status!==200){complete=false;continue;}
    if(!operation.duplicateChecked){const replay=await request(`${prefix}/character-commands/receipt`,operation.receipt,character,true,operation.account);if(replay.status!==200)throw new Error('Receipt replay refused');operation.duplicateChecked=true;}
   }
   for(const [account,state] of accounts) {
    const projection=await request(`${prefix}/account-closure`,state.projection,character,true,account);
    if(projection.status!==200)complete=false;
   }
   const accepted=[];
   for(const [account,state] of portfolios) {
    if(faults.get(account)==='missing_lcfa'){complete=false;continue;}
    // An accepted revision is final. Repeating every roster would exhaust the rate limit.
    if(!state.accepted)state.accepted=(await request(`${prefix}/native-account-characters`,state.raw,portfolio)).status===200;
    if(state.accepted)accepted.push(state);
    else complete=false;
   }
   if(complete&&(accounts.size||portfolios.size)){
    const now=String(Math.floor(Date.now()/1000));
    const watermark=await request(`${prefix}/native-account-characters/watermark`,{contract_version:1,operation:'PublishProjectionWatermarkV1',source_authority:authority,projection_epoch:'3',complete_through:now,observed_at:now},portfolio);
    if(watermark.status===200)for(const state of accepted)state.published=true;
    await request(`${prefix}/account-closure/watermark`,{contract_version:2,operation:'PublishProjectionWatermarkV1',source_authority:authority,family:'account_closure',projection_epoch:'3',complete_through:now,observed_at:now},character,true);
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
    const empty=input?.character_id===undefined&&input?.world_id===undefined;
    if(!uuid.test(input?.account_id)||(!empty&&!['character_id','world_id'].every(key=>uuid.test(input[key])))){
     res.writeHead(400).end();return;
    }
    try{
     await publishCharacter(input);
     res.setHeader('content-type','application/json');
     res.end(JSON.stringify(empty ? {} : {name:fixtureName(input.character_id)}));
    }catch{res.writeHead(503).end();}
   });
   return;
  }
  if(req.method==='GET'&&req.url==='/health'){res.end('ok');return;}
  res.writeHead(404);res.end();
 });
 // Publishes an empty LCFA portfolio or adds a synthetic character, then waits for one
 // complete exchange, so the portal holds a fresh snapshot and watermark for it.
 const fixtureName=characterId=>`Fixture ${characterId.slice(-12)}`;
 async function publishCharacter({account_id,character_id,world_id}) {
  if(['CLOSED_DETACHED','FINALIZED'].includes(accounts.get(account_id)?.state))throw new Error('Account is detached');
  const characters=character_id===undefined ? new Map() : new Map(portfolios.get(account_id)?.characters);
  if(character_id!==undefined){
   characters.set(character_id,{character_id,world_id,name:fixtureName(character_id),availability:'AVAILABLE'});
  }
  const state=publishRoster(account_id,characters,Math.floor(Date.now()/1000));
  const published=()=>{
   const current=portfolios.get(account_id);
   return current.revision>=state.revision&&current.published&&(character_id===undefined ? current.characters.size===0 : current.characters.has(character_id));
  };
  const deadline=Date.now()+20000;
  while(!published()&&Date.now()<deadline){if(busy)await new Promise(resolve=>setTimeout(resolve,100));else await tick();}
  if(!published())throw new Error('LCFA portfolio publication refused');
 }
 return {publicKeyHex,keyId,publishCharacter,controlURL:`http://127.0.0.1:${controlPort}`,async start(){await new Promise(resolve=>control.listen(controlPort,'127.0.0.1',resolve));timer=setInterval(tick,5000);await tick();},async stop(){stopped=true;clearInterval(timer);await new Promise(resolve=>control.close(resolve));}};
}
