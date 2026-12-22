import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { expect } from '@playwright/test';
import { query } from '../staff-rbac-helpers.mjs';

const projection = 'authz.ownership.fixture';
const contract = new URL('../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md', import.meta.url);
const golden = readFileSync(contract, 'utf8').split('\n')
  .find(line => line.startsWith('{') && line.includes('"record_kind":"HUNT_SEGMENT"'));

// No game producer reaches the isolated portal, so its character feed is empty. Hunt reads
// need current ownership: publish the feed for these reads only and leave it as it was.
export async function withOwnershipFeed(run) {
  const [feed] = await query(`
    SELECT highest_epoch,watermark_epoch,source_authority,complete_through,observed_at
    FROM account_character_feed WHERE id=1
  `);
  expect(feed.source_authority, 'the isolated portal has no character feed').toBeNull();
  try {
    await refreshOwnershipFeed();
    return await run();
  } finally {
    await query(`
      DELETE FROM account_characters WHERE account_id IN
        (SELECT account_id FROM account_character_snapshots WHERE source_authority=$1)
    `, [projection]);
    await query('DELETE FROM account_character_snapshots WHERE source_authority=$1', [projection]);
    await query(`
      UPDATE account_character_feed
      SET highest_epoch=$1,watermark_epoch=$2,source_authority=$3,complete_through=$4,observed_at=$5 WHERE id=1
    `, [feed.highest_epoch, feed.watermark_epoch, feed.source_authority, feed.complete_through, feed.observed_at]);
  }
}

// Ownership reads refuse a feed that is older than 30 seconds.
export async function refreshOwnershipFeed() {
  await query(`
    UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,
      complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,
      observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint
    WHERE id=1
  `, [projection]);
}

// Two finished hunts of one character that `accountId` owns.
export async function seedHunts(accountId) {
  const source = process.env.PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY;
  expect(Boolean(source), 'local journal source authority').toBe(true);
  const [ids] = await query(`
    SELECT uuidv7() AS character, uuidv7() AS generation, uuidv7() AS first, uuidv7() AS second,
           (SELECT id FROM world_status ORDER BY id LIMIT 1) AS world
  `);
  await query(`
    INSERT INTO account_character_snapshots
      (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
    VALUES($1,$2,'1','1',floor(extract(epoch FROM clock_timestamp()))::bigint,sha256('local fixture'::bytea))
  `, [accountId, projection]);
  await query(`
    INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
    VALUES($1,$2,$3,'Local Matrix Hunter','AVAILABLE')
  `, [accountId, ids.character, ids.world]);
  await query(`
    INSERT INTO pd_ownership_baselines
      (character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,
       projection_epoch,recovery_generation,accepted_at)
    VALUES($1,$2,$3,1,1,1,1,1,clock_timestamp()-interval '15 minutes')
  `, [ids.character, accountId, ids.world]);
  await query(`
    INSERT INTO pd_g9_streams
      (source_authority,account_id,stream_generation,admitted,recovery_generation,highest_seen,stored_through,applied_through)
    VALUES($1,$2,$3,true,1,2,2,2)
  `, [source, accountId, ids.generation]);
  const ended = Math.floor(Date.now() / 1000) - 60;
  for (const [index, session] of [ids.first, ids.second].entries()) {
    const revision = index + 1;
    const [{ segment }] = await query('SELECT uuidv7() AS segment');
    const envelope = Object.assign(JSON.parse(golden), {
      source_authority: source, account_id: accountId, stream_generation: ids.generation, source_revision: String(revision),
    });
    const record = Object.assign(envelope.record, {
      session_id: session, segment_id: segment, character_id: ids.character, character_revision: '1', world_id: ids.world,
      started_at: String(ended - 600), ended_at: String(ended), duration_seconds: '600', experience_gained: '600',
      places: [{ place_key: 'place:forest', duration_seconds: '600' }], rare_drop_count: 0,
    });
    const bytes = Buffer.from(JSON.stringify(envelope));
    await query(`
      INSERT INTO pd_g9_records
        (source_authority,account_id,stream_generation,source_revision,record_kind,session_id,segment_id,business_id,
         segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at)
      VALUES($1,$2,$3,$4,'HUNT_SEGMENT',$5,$6,$6,0,$7,$8,$9,$10,true,$11)
    `, [source, accountId, ids.generation, revision, session, segment, ids.character,
      createHash('sha256').update(bytes).digest(), bytes, record, ended + 3600]);
  }
  return [ids.first, ids.second];
}
