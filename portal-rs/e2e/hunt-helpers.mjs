import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {expect} from './fixtures.mjs';
import {uuid7} from './support/bazaar-game.mjs';

// Two finished G-9 hunts of `account` on a character it owns; `foreign` never owns it.
export async function seedHunts(db, page, account, foreign, {
  places = ['place:forest', 'place:cave'], experience = ['600', '1200'],
} = {}) {
  const ids = {character: uuid7(), generation: uuid7(), first: uuid7(), second: uuid7()};
  expect((await page.request.post('/__bazaar_game/seed', {
    data: {
      seller: foreign, buyer: account, kind: 'item', asset_id: uuid7(),
      seller_character_id: uuid7(), buyer_character_id: ids.character,
    },
  })).status()).toBe(201);
  const baseline = await db.query(
    `UPDATE pd_ownership_baselines SET accepted_at=now()-interval '1 hour'
      WHERE character_id=$1 AND account_id=$2 RETURNING world_id`, [ids.character, account],
  );
  expect(baseline.rowCount).toBe(1);
  const source = 'g9.browser.fixture';
  await db.query(
    `INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,recovery_generation,
      highest_seen,stored_through,applied_through) VALUES($1,$2,$3,true,3,2,2,2)`,
    [source, account, ids.generation],
  );
  const contract = readFileSync(new URL('../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md', import.meta.url), 'utf8');
  const golden = contract.split('\n').find(line => line.startsWith('{') && line.includes('"record_kind":"HUNT_SEGMENT"'));
  const ended = Math.floor(Date.now() / 1000) - 60;
  for (const [index, id] of [ids.first, ids.second].entries()) {
    const revision = index + 1;
    const envelope = Object.assign(JSON.parse(golden), {
      source_authority: source, account_id: account, stream_generation: ids.generation, source_revision: String(revision),
    });
    const facts = Object.assign(envelope.record, {
      session_id: id, segment_id: uuid7(), character_id: ids.character, world_id: baseline.rows[0].world_id,
      started_at: String(ended - 600), ended_at: String(ended), duration_seconds: '600',
      experience_gained: experience[index], experience_lost: '20', places: [{place_key: places[index], duration_seconds: '600'}],
      loot: [{item_key: 'item:gold', quantity: '10'}], supplies: [{item_key: 'item:potion', quantity: '2'}],
      monsters_killed: [{monster_key: 'monster:rat', count: '3'}],
      damage_dealt: [{damage_type_key: 'damage:fire', source_kind: 'SELF', source_key: null, amount: '42'}],
      damage_taken: [{damage_type_key: 'damage:physical', source_kind: 'MONSTER', source_key: 'monster:rat', amount: '10'}],
      healing_done: '12', healing_received: '4', rare_drop_count: 0,
    });
    const bytes = Buffer.from(JSON.stringify(envelope));
    await db.query(
      `INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,
        session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at)
       VALUES($1,$2,$3,$4,'HUNT_SEGMENT',$5,$6,$6,0,$7,$8,$9,$10,true,$11)`,
      [source, account, ids.generation, revision, id, facts.segment_id, ids.character,
        createHash('sha256').update(bytes).digest(), bytes, facts, ended + 3600],
    );
  }
  return ids;
}
