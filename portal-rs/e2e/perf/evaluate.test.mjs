import assert from 'node:assert/strict';
import { test } from 'node:test';
import { evaluate, summarize } from './evaluate.mjs';

test('nearest-rank p95 and p99 use numerical order without changing the input', () => {
  const samples = Array.from({ length: 100 }, (_, index) => 100 - index);
  assert.deepEqual(summarize(samples), { count: 100, p95: 95, p99: 99, max: 100 });
  assert.equal(samples[0], 100);
});

test('absolute gates are strict and first frame and build gate every trial', () => {
  assert.equal(evaluate('public', [149.99]).passed, true);
  assert.equal(evaluate('public', [150]).passed, false);
  assert.equal(evaluate('internal', [251]).passed, false);
  assert.equal(evaluate('tools', [199]).passed, true);
  assert.equal(evaluate('atlas-cpu-frame', [16]).passed, false);
  assert.equal(evaluate('atlas-first-frame', [...Array(100).fill(100), 2500]).passed, false);
  assert.equal(evaluate('incremental-content-build', [2700000]).passed, false);
});

test('gateway compares p99 against the baseline and accepts equality', () => {
  const baseline = Array.from({ length: 100 }, (_, index) => index + 1);
  assert.equal(evaluate('gateway', [99], baseline).passed, true);
  assert.equal(evaluate('gateway', [100], baseline).passed, false);
  assert.throws(() => evaluate('gateway', [1]), /nonempty/);
});

test('invalid measurements cannot pass', () => {
  for (const invalid of [[], [-1], [NaN], [Infinity], ['1']]) {
    assert.throws(() => evaluate('public', invalid), /finite/);
  }
});
