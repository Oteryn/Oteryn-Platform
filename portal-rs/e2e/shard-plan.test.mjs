import assert from 'node:assert/strict';
import { test } from 'node:test';
import { durations, planShard, planShards, testDurations } from './shard-plan.mjs';

const routes = 'specs/routes.spec.mjs';
const matrix = 'mutation/matrix.spec.mjs';
const fixture = (file, count = 2) => ({
  file,
  tests: Array.from({ length: count }, (_, index) => ({
    id: `${file}#${index}`,
    selector: `${file} › test ${index}`,
  })),
});
const files = Object.keys(durations).map(file => fixture(file, file === routes ? 384 : file === matrix ? 76 : 2));
const shardCount = 6;

test('assigns every test to exactly one shard and only splits files opted into per-test planning', () => {
  const shards = planShards(files, shardCount);
  const assigned = shards.flatMap(shard => shard.ids);
  assert.equal(new Set(assigned).size, assigned.length);
  assert.deepEqual(assigned.sort(), files.flatMap(file => file.tests.map(test => test.id)).sort());
  for (const file of [routes, matrix]) {
    assert.ok(shards.every(shard => !shard.selectors.includes(file)));
    assert.ok(shards.filter(shard => shard.selectors.some(selector => selector.startsWith(file + ' › '))).length > 1);
  }
  assert.throws(() => planShards([...files, files[0]], shardCount), /exactly one shard/);
});

test('produces the same plan regardless of discovery order', () => {
  const reversed = [...files].reverse().map(file => ({ ...file, tests: [...file.tests].reverse() }));
  assert.deepEqual(planShards(files, shardCount), planShards(reversed, shardCount));
});

test('keeps six shards within 15% of ideal', () => {
  const total = Object.values(durations).reduce((sum, seconds) => sum + seconds, 0);
  const shards = planShards(files, shardCount);
  assert.ok(Math.abs(shards.reduce((sum, shard) => sum + shard.seconds, 0) - total) < 1e-8);
  const ideal = total / shardCount;
  for (const shard of shards) {
    assert.ok(shard.ids.length > 0);
    assert.ok(Math.abs(shard.seconds - ideal) <= 0.15 * ideal);
  }
});

test('weighs split tests by their own measured time and unmeasured ones by the file average', () => {
  const [slow, ...rest] = fixture(matrix, 5).tests;
  const shards = planShards([{ file: matrix, tests: [slow, ...rest] }], 2, { [matrix]: 50 }, { [slow.selector]: 40 });
  assert.deepEqual(shards.map(shard => [shard.ids, shard.seconds]), [
    [[slow.id], 40],
    [rest.map(({ id }) => id), 40],
  ]);
  for (const [selector, seconds] of Object.entries(testDurations)) {
    assert.ok([routes, matrix].some(file => selector.startsWith(file + ' › ')));
    assert.ok(seconds >= 0);
  }
});

test('uses the median for new files, preserves zero timings and omits deleted files', () => {
  const measured = { 'zero.spec.mjs': 0, 'deleted.spec.mjs': 6, 'known.spec.mjs': 30, 'other-deleted.spec.mjs': 12 };
  const names = ['known.spec.mjs', 'new.spec.mjs', 'zero.spec.mjs'];
  assert.deepEqual(planShards(names.map(file => fixture(file, 1)), 3, measured), names.map((file, index) => ({
    selectors: [file], ids: [`${file}#0`], seconds: [30, 9, 0][index],
  })));
});

test('formats nested test titles, validates the project and rejects empty shards', () => {
  const report = {
    config: { projects: [{ name: 'en-1440' }, { name: 'pl-1440' }] },
    errors: [],
    suites: [{ file: routes, specs: [], suites: [{ title: 'nested', specs: [
      { id: 'test-id', file: routes, title: 'case', tests: [{ projectName: 'en-1440' }] },
    ] }] }],
  };
  assert.deepEqual(planShard('en-1440', 1, 2, report).selectors, [`${routes} › nested › case`]);
  assert.throws(() => planShard('en-1440', 2, 2, report), /No tests assigned/);
  assert.throws(() => planShard('pl-1440', 1, 2, report), /successful Playwright list/);
});

test('selects a test imported from another module by the file that declares it', () => {
  const spec = (file, title) => ({ id: `${file}#${title}`, file, title, tests: [{ projectName: 'en-1440' }] });
  const cases = 'mutation/invalid-field-cases.mjs';
  const report = file => ({
    config: { projects: [{ name: 'en-1440' }] },
    errors: [],
    suites: [{ file, specs: [spec(file, 'own'), spec(cases, 'imported')] }],
  });
  for (const file of [matrix, 'specs/account.spec.mjs']) {
    assert.deepEqual(planShard('en-1440', 1, 1, report(file)).selectors.sort(),
      [`${cases} › imported`, `${file} › own`].sort());
  }
});

test('assigns a filtered smoke project to one shard using only the listed tests', () => {
  const file = 'specs/ui-consistency.spec.mjs';
  const suite = (file, specs) => ({ file, specs });
  const spec = (id, title) => ({ id, file, title, tests: [{ projectName: 'en-390' }] });
  const report = {
    config: { projects: [{ name: 'en-390' }] },
    errors: [],
    suites: [
      suite(file, [spec('sign-in', 'sign-in'), spec('navigation', 'navigation')]),
      suite('specs/account.spec.mjs', []),
    ],
  };
  const plan = planShard('en-390', 1, 1, report);
  assert.deepEqual(plan.ids, ['navigation', 'sign-in']);
  assert.deepEqual(plan.selectors, [file]);
});
