import {test,expect} from '../fixtures.mjs';
import {register,login,submit,pool,exportOptions} from '../helpers.mjs';
import {seededAccount} from '../staff-rbac-helpers.mjs';
test.setTimeout(240_000);
async function sudo(page,lang,account){await page.goto(`/${lang}/account/sudo`);await submit(page,'main form',{current_password:account.password});}
async function fault(account_id,mode){const response=await fetch(`${process.env.PORTAL_E2E_GAME_CLOSURE_CONTROL_URL}/fault`,{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({account_id,mode})});expect(response.status).toBe(200);}
async function requestDeletion(page,lang,account){await login(page,lang,account);await sudo(page,lang,account);await page.goto(`/${lang}/account/privacy/delete`);await submit(page,'main form',{current_password:account.password,confirmation:'TERMINATE'});await expect(page).toHaveURL(/login/);}
// Test clock advancement only: no command, receipt, proof or eligibility is seeded.
async function advanceGrace(db,account){await db.query("UPDATE account_terminations SET created_at=now()-interval '15 days',scheduled_for=now()-interval '1 day' WHERE account_id=$1 AND cancelled_at IS NULL AND finalized_at IS NULL",[account]);}
test('verified Game receipt finalizes deletion after grace; finalized accounts cannot log in',async({page},info)=>{
 const lang=info.project.metadata.locale,account=await register(page,lang),db=pool();
 try{
  const id=(await db.query('SELECT id FROM accounts WHERE email=$1',[account.email])).rows[0].id;
  await requestDeletion(page,lang,account);
  let state=await db.query('SELECT finalized_at,scheduled_for>now() AS grace FROM account_terminations WHERE account_id=$1',[id]);expect(state.rows[0].finalized_at).toBeNull();expect(state.rows[0].grace).toBe(true);
  expect(Number((await db.query('SELECT count(*) AS n FROM plat3_closure_commands c JOIN plat3_closure_work w USING(termination_id) WHERE w.account_id=$1',[id])).rows[0].n)).toBe(0);
  await advanceGrace(db,id);
  await expect.poll(async()=>(await db.query('SELECT status FROM accounts WHERE id=$1',[id])).rows[0].status,{timeout:90_000}).toBe('closed');
  expect((await db.query('SELECT finalized_at FROM account_terminations WHERE account_id=$1',[id])).rows[0].finalized_at).not.toBeNull();
  expect((await db.query('SELECT resolution FROM plat3_closure_work WHERE account_id=$1',[id])).rows[0].resolution).toBe('FINALIZE');
  const evidence=await db.query("SELECT r.receipt_sha256,c.intent_sha256 FROM plat3_closure_receipts r JOIN plat3_closure_commands c USING(operation_id) JOIN plat3_closure_work w USING(termination_id) WHERE w.account_id=$1 AND c.command='CloseAccount'",[id]);expect(evidence.rows).toHaveLength(1);expect(evidence.rows[0].receipt_sha256.length).toBe(32);
  await login(page,lang,account);await expect(page).toHaveURL(/login/);await expect(page.locator('[role=alert]')).toBeVisible();
 }finally{await db.end();}
});
test('Game publication from an unauthenticated identity stays pending; cancellation remains available after grace',async({page},info)=>{
 const lang=info.project.metadata.locale,account=await register(page,lang),db=pool();
 try{
  const id=(await db.query('SELECT id FROM accounts WHERE email=$1',[account.email])).rows[0].id;await fault(id,'wrong_identity');
  await requestDeletion(page,lang,account);await advanceGrace(db,id);
  await expect.poll(async()=>Number((await db.query("SELECT count(*) AS n FROM plat3_closure_commands c JOIN plat3_closure_work w USING(termination_id) WHERE w.account_id=$1 AND c.command='CloseAccount'",[id])).rows[0].n),{timeout:90_000}).toBe(1);
  await page.waitForTimeout(6500); // At least one real producer publication/worker cycle.
  expect((await db.query('SELECT finalized_at FROM account_terminations WHERE account_id=$1',[id])).rows[0].finalized_at).toBeNull();
  expect(Number((await db.query('SELECT count(*) AS n FROM plat3_closure_receipts r JOIN plat3_closure_commands c USING(operation_id) JOIN plat3_closure_work w USING(termination_id) WHERE w.account_id=$1',[id])).rows[0].n)).toBe(0);
  await login(page,lang,account);await sudo(page,lang,account);await page.goto(`/${lang}/account/privacy/delete`);await submit(page,'form[action$="/cancel"]',{current_password:account.password});
  const state=(await db.query('SELECT cancelled_at,finalized_at FROM account_terminations WHERE account_id=$1',[id])).rows[0];expect(state.cancelled_at).not.toBeNull();expect(state.finalized_at).toBeNull();
  expect((await db.query('SELECT resolution FROM plat3_closure_work WHERE account_id=$1',[id])).rows[0].resolution).toBe('CANCEL');
  const restoring=lang==='pl'?'Przywracanie konta w grze trwa':'Game restoration is pending';
  await expect(page.locator('main [role=status]').first()).toContainText(restoring);
  await fault(id,'valid');
  await expect.poll(async()=>Number((await db.query("SELECT count(*) AS n FROM plat3_closure_receipts r JOIN plat3_closure_commands c USING(operation_id) JOIN plat3_closure_work w USING(termination_id) WHERE w.account_id=$1 AND c.command='ResolveAccountClosure' AND convert_from(r.receipt,'UTF8')::jsonb->'result_data'->>'closure_state'='CANCELLED'",[id])).rows[0].n),{timeout:90_000}).toBe(1);
  await expect.poll(async()=>(await db.query("SELECT convert_from(snapshot,'UTF8')::jsonb->'closures'->0->>'closure_state' AS state FROM plat3_closure_snapshots WHERE account_id=$1",[id])).rows[0]?.state,{timeout:90_000}).toBe('CANCELLED');
  await page.goto(`/${lang}/account/privacy/delete`);
  await expect(page.locator('main [role=status]').first()).not.toContainText(restoring);
 }finally{await db.end();}
});

async function publishRosterCharacter(db, account_id) {
  const {character_id, world_id} = (await db.query(
    "SELECT uuidv7() AS character_id,id AS world_id FROM world_status WHERE name='Local Bazaar World'",
  )).rows[0];
  const publish = body => fetch(`${process.env.PORTAL_E2E_GAME_CLOSURE_CONTROL_URL}/portfolio`, {
    method: 'POST',
    headers: {'content-type': 'application/json'},
    body: JSON.stringify({account_id, character_id, world_id, ...body}),
  });
  expect((await publish({character_id: 'invalid'})).status).toBe(400);
  expect((await publish()).status).toBe(200);
  return {character_id, publish};
}

async function roster(db, account) {
  return (await db.query(
    `SELECT s.projection_revision AS revision,s.invalid,
            f.complete_through>=s.source_observed_at AS covered,
            ARRAY(SELECT character_id FROM account_characters WHERE account_id=s.account_id ORDER BY character_id) AS characters
     FROM account_character_snapshots s CROSS JOIN account_character_feed f WHERE s.account_id=$1`,
    [account],
  )).rows[0];
}

async function attempts(db, account, command) {
  return (await db.query(
    `SELECT c.operation_id,c.termination_id,w.generation::text,
            convert_from(r.receipt,'UTF8')::jsonb AS receipt
     FROM plat3_closure_commands c JOIN plat3_closure_work w USING(termination_id)
     LEFT JOIN plat3_closure_receipts r USING(operation_id)
     WHERE w.account_id=$1 AND c.command=$2 ORDER BY c.source_revision`,
    [account, command],
  )).rows;
}

async function expectClosure(db, account, state) {
  await expect.poll(async () => (await db.query(
    "SELECT convert_from(snapshot,'UTF8')::jsonb->'closures'->0->>'closure_state' AS state FROM plat3_closure_snapshots WHERE account_id=$1 AND NOT invalid",
    [account],
  )).rows[0]?.state, {timeout: 40_000}).toBe(state);
}

async function cancelDeletion(page, lang, account) {
  await login(page, lang, account);
  await sudo(page, lang, account);
  await page.goto(`/${lang}/account/privacy/delete`);
  await submit(page, 'form[action$="/cancel"]', {current_password: account.password});
}

test('a published roster detaches at a new revision and the worker finalizes', async ({page}, info) => {
  const lang = info.project.metadata.locale, account = await seededAccount(lang), db = pool();
  try {
    const {id} = account;
    const {character_id, publish} = await publishRosterCharacter(db, id);
    expect(await roster(db, id)).toEqual({revision: '1', invalid: false, covered: true, characters: [character_id]});

    await requestDeletion(page, lang, account);
    await advanceGrace(db, id);
    await expectClosure(db, id, 'FINALIZED');
    const [close] = await attempts(db, id, 'CloseAccount');
    expect(close.receipt.result_data).toMatchObject({
      closure_state: 'CLOSED_DETACHED', detached_characters: '1', projection_revision: '2',
    });
    await expect.poll(() => roster(db, id)).toEqual({revision: '3', invalid: false, covered: true, characters: []});
    expect((await db.query('SELECT status FROM accounts WHERE id=$1', [id])).rows[0].status).toBe('closed');
    expect((await publish()).status).toBe(503);
    expect(await roster(db, id)).toEqual({revision: '3', invalid: false, covered: true, characters: []});
  } finally {
    await db.end();
  }
});

test('cancellation restores a detached roster and permits another roster publication', async ({page}, info) => {
  const lang = info.project.metadata.locale, account = await seededAccount(lang), db = pool();
  const {id} = account;
  try {
    const {character_id, publish} = await publishRosterCharacter(db, id);
    await fault(id, 'missing_lcfa');
    await requestDeletion(page, lang, account);
    await advanceGrace(db, id);
    await expectClosure(db, id, 'CLOSED_DETACHED');
    expect((await publish()).status).toBe(503);
    await cancelDeletion(page, lang, account);
    await expectClosure(db, id, 'CANCELLED');
    await fault(id, 'valid');

    await expect.poll(() => roster(db, id), {timeout: 40_000}).toEqual({
      revision: '3', invalid: false, covered: true, characters: [character_id],
    });
    await page.goto('/account');
    await expect(page.locator('[data-account-overview]')).toContainText(`Fixture ${character_id.slice(-12)}`);
    const dataExport = await page.request.post(`/${lang}/account/privacy/export`, await exportOptions(page, lang));
    expect(dataExport.status()).toBe(200);
    const [cancelled] = (await dataExport.json()).account_terminations;
    const [close] = await attempts(db, id, 'CloseAccount');
    expect(cancelled.id).toBe(close.termination_id);
    expect(cancelled.cancelled_at).not.toBeNull();
    expect(cancelled.finalized_at).toBeNull();
    const additions = await Promise.all([publishRosterCharacter(db, id), publishRosterCharacter(db, id)]);
    expect(await roster(db, id)).toEqual({
      revision: '5', invalid: false, covered: true,
      characters: [character_id, ...additions.map(entry => entry.character_id)].sort(),
    });

    await requestDeletion(page, lang, account);
    await advanceGrace(db, id);
    await expectClosure(db, id, 'FINALIZED');
    await expect.poll(() => roster(db, id)).toEqual({revision: '7', invalid: false, covered: true, characters: []});
  } finally {
    await fault(id, 'valid');
    await db.end();
  }
});

test('cancel before first Game delivery receipts the superseded Close without detaching', async ({page}, info) => {
  const lang = info.project.metadata.locale, account = await seededAccount(lang), db = pool();
  const {id} = account;
  try {
    const {character_id} = await publishRosterCharacter(db, id);
    await fault(id, 'hold');
    await requestDeletion(page, lang, account);
    await advanceGrace(db, id);
    await expect.poll(async () => (await attempts(db, id, 'CloseAccount')).length, {timeout: 40_000}).toBe(1);
    const [first] = await attempts(db, id, 'CloseAccount');
    expect(first.receipt).toBeNull();

    await cancelDeletion(page, lang, account);
    await fault(id, 'valid');
    await expectClosure(db, id, 'CANCELLED');
    const [superseded] = await attempts(db, id, 'CloseAccount');
    expect(superseded.operation_id).toBe(first.operation_id);
    expect(superseded.receipt).toMatchObject({
      outcome: 'REJECTED', result_code: 'CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION', result_data: null,
    });

    await expect.poll(() => roster(db, id)).toEqual({
      revision: '2', invalid: false, covered: true, characters: [character_id],
    });
  } finally {
    await fault(id, 'valid');
    await db.end();
  }
});

test('a fresh Close finalizes after an earlier detached closure was cancelled', async ({page}, info) => {
  const lang = info.project.metadata.locale, account = await seededAccount(lang), db = pool();
  const {id} = account;
  try {
    await fault(id, 'missing_lcfa');
    await requestDeletion(page, lang, account);
    await advanceGrace(db, id);
    await expectClosure(db, id, 'CLOSED_DETACHED');
    const [first] = await attempts(db, id, 'CloseAccount');
    expect(first.receipt.outcome).toBe('COMMITTED');
    await cancelDeletion(page, lang, account);
    await expectClosure(db, id, 'CANCELLED');
    await fault(id, 'valid');

    await requestDeletion(page, lang, account);
    await advanceGrace(db, id);
    await expectClosure(db, id, 'FINALIZED');
    const [replayed, fresh] = await attempts(db, id, 'CloseAccount');
    expect(replayed).toEqual(first);
    expect(fresh.operation_id).not.toBe(first.operation_id);
    expect(fresh.termination_id).not.toBe(first.termination_id);
    expect(Number(fresh.generation)).toBeGreaterThan(Number(first.generation));
    expect(fresh.receipt).toMatchObject({outcome: 'COMMITTED', result_data: {closure_state: 'CLOSED_DETACHED'}});
  } finally {
    await fault(id, 'valid');
    await db.end();
  }
});
