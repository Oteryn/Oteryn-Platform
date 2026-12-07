import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const script = source => readFileSync(new URL(source, import.meta.url), 'utf8');
const js = script('../templates/admin/log_search.js');

test('an open diagnostic tail drops its rows and search when the receipt expires', () => {
  let now = 1100;
  let removed = false;
  let input;
  const timers = [];
  const events = new Map();
  const status = { textContent: 'Fresh', dataset: { expiredLabel: 'Unavailable' } };
  const verified = { textContent: 'Last update · 2026-11-05T12:00:00Z' };
  const nodes = {
    'log-result': { dataset: { remainingMs: '1200' }, remove() { removed = true; } },
    'log-result-state': status,
    'log-search-controls': { hidden: true },
    'log-lines': { rows: [{ cells: [{ textContent: 'queue_full' }] }] },
    'log-search': {
      value: 'queue',
      addEventListener(_, handler) { input = handler; },
      removeEventListener(_, handler) { if (input === handler) input = undefined; },
    },
    'log-search-empty': {},
  };
  const addEventListener = (event, handler) => events.set(event, handler);
  runInNewContext(js, {
    Date: { now: () => { throw new Error('wall clock must not be consulted'); } },
    performance: { now: () => now },
    document: { getElementById: id => nodes[id], addEventListener },
    window: { addEventListener },
    setTimeout: (handler, delay) => timers.push({ handler, delay }),
  });
  input();
  assert.equal(nodes['log-lines'].rows[0].hidden, false);
  assert.equal(status.textContent, 'Fresh');
  assert.equal(timers[0]?.delay, 100);

  now = 1200;
  events.get('visibilitychange')();
  timers[0].handler();
  assert.equal(status.textContent, 'Unavailable');
  assert.equal(removed, true);
  assert.equal(input, undefined);
  assert.equal(verified.textContent, 'Last update · 2026-11-05T12:00:00Z');
});


test('legacy log tables use the same expiry without needing search controls', () => {
  const status = { textContent: 'Fresh', dataset: { expiredLabel: 'Stale' } };
  let removed = false;
  const nodes = {
    'log-result': { dataset: { remainingMs: '100' }, remove() { removed = true; } },
    'log-result-state': status,
  };
  runInNewContext(js, {
    performance: { now: () => 100 },
    document: { getElementById: id => nodes[id] },
  });
  assert.equal(removed, true);
  assert.equal(status.textContent, 'Stale');
});
