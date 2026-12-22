import assert from 'node:assert/strict';
import { test } from 'node:test';
import { budget, counterDelta, markdown, median, perLogin } from './report.mjs';

test('a burst keeps its own charges and counts, and the settings stay', () => {
  const phase = count => ({ count, wallNs: count * 1e6, cpuNs: 0, buckets: { 40: count } });
  const before = { build: 'x', hashLimit: 3, connectionLimit: 16, tlsLimit: 64, tlsPeak: 5, processCpuNs: 10, counts: { tlsDropped: 1 }, phases: { connection: phase(1) }, routes: {}, charges: [[1, 0, 0, 1, 1]] };
  const after = { ...before, tlsPeak: 9, processCpuNs: 30, counts: { tlsDropped: 4 }, phases: { connection: phase(3) }, charges: [...before.charges, [1, 1000, 0, 900, 50], [2, 3000, 2500, 3400, 60]] };
  const delta = counterDelta(before, after);
  assert.equal(delta.connectionLimit, 16);
  assert.equal(delta.tlsPeak, 9);
  assert.equal(delta.counts.tlsDropped, 3);
  assert.equal(delta.phases.connection.count, 2);
  const row = budget(delta.charges);
  assert.deepEqual([row.charges, row.queued, row.turnMs.p50, row.lockMs.max, row.holdMs.max], [2, 1, 2, 2.5, 0.9]);
  const burst = perLogin({ path: 'full', players: 2, granted: 2, refused: 0, failed: 0, retries: 0, wholeMs: { p50: 1, p95: 2, max: 3 }, system: { processes: { serve: { cpuSeconds: 1 } } }, counters: { serve: delta } }, 4);
  assert.match(markdown([{ name: 'base', bursts: [burst] }]), /\| full \| 2 \| base \| 1 \| 2 \|/);
  assert.equal(median([3, 1]), 2);
  assert.equal(budget([]).lockMs, null);
});
