import assert from 'node:assert/strict';
import { test } from 'node:test';
import { durations, planShard, planShards } from './shard-plan.mjs';

const files = Object.keys(durations);
const shardCount = 6;

test('assigns every spec to exactly one shard', () => {
  const assigned = planShards(files, shardCount).flatMap(shard => shard.files);
  assert.equal(new Set(assigned).size, assigned.length);
  assert.deepEqual(assigned.sort(), [...files].sort());
  assert.throws(() => planShards([...files, files[0]], shardCount), /exactly one shard/);
});

test('produces the same plan regardless of discovery order', () => {
  assert.deepEqual(planShards(files, shardCount), planShards([...files].reverse(), shardCount));
});

test('keeps six shards within 25% of ideal, with the largest spec as a floor', () => {
  const samples = Object.values(durations);
  const ideal = samples.reduce((sum, seconds) => sum + seconds, 0) / shardCount;
  const limit = Math.max(1.25 * ideal, ...samples);
  for (const shard of planShards(files, shardCount)) {
    assert.ok(shard.files.length > 0);
    const seconds = shard.files.reduce((sum, file) => sum + durations[file], 0);
    assert.equal(shard.seconds, seconds);
    assert.ok(seconds <= limit, `${seconds} seconds exceeds the ${limit} second limit`);
  }
});

test('uses the median for new files, preserves zero timings and omits deleted files', () => {
  const measured = { 'zero.spec.mjs': 0, 'deleted.spec.mjs': 6, 'known.spec.mjs': 30, 'other-deleted.spec.mjs': 12 };
  const files = ['zero.spec.mjs', 'new.spec.mjs', 'known.spec.mjs'];
  assert.deepEqual(planShards(files, 3, measured), [
    { files: ['known.spec.mjs'], seconds: 30 },
    { files: ['new.spec.mjs'], seconds: 9 },
    { files: ['zero.spec.mjs'], seconds: 0 },
  ]);
});

test('plans against the selected project and rejects empty shards', () => {
  const file = 'specs/routes.spec.mjs';
  const report = {
    config: { projects: [{ name: 'en-1440' }, { name: 'pl-1440' }] },
    errors: [],
    suites: [{ file, specs: [], suites: [{ specs: [{ tests: [{ projectName: 'en-1440' }] }] }] }],
  };
  assert.deepEqual(planShard('en-1440', 1, 2, report), [file]);
  assert.throws(() => planShard('en-1440', 2, 2, report), /No tests assigned/);
  assert.throws(() => planShard('pl-1440', 1, 2, report), /successful Playwright list/);
});
