import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { EventEmitter } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { atlasBrowserEnv, atlasPanResult, frameWork, measurePan, measurePanResult, panDirections, panFrames } from './atlas.mjs';
import { evaluate } from './evaluate.mjs';
import { recordAtlas } from './run.mjs';

const exec = promisify(execFile);

test('Atlas keeps the 119-frame p95 above budget without a trailing idle sample', () => {
  const events = [];
  for (let index = 0; index <= 121; index++) {
    const ts = index * 20_000;
    const name = index > 0 && index <= 119 ? 'atlas-perf-redrawn-frame' : 'atlas-perf-frame';
    events.push({ name, cat: 'blink.user_timing', pid: 1, tid: 2, ts });
    if (index < 119) {
      events.push({ name: 'RunTask', ph: 'X', pid: 1, tid: 2, ts: ts + 100,
        dur: index >= 113 ? 18_000 : 2_000 });
    }
  }
  const samples = frameWork(events, 119);
  const result = evaluate('atlas-cpu-frame', samples);
  assert.equal(result.observed.p95, 18);
  assert.equal(result.passed, false);
  assert.equal(samples.length, 119);
});

test('Atlas counts each post-pan image redraw once when its rAF follows the sampler', () => {
  const mark = (ts, name = 'atlas-perf-frame') => ({ name, cat: 'blink.user_timing', pid: 1, tid: 2, ts });
  const task = (ts, dur) => ({ name: 'RunTask', ph: 'X', pid: 1, tid: 2, ts, dur });
  const redraw = 'atlas-perf-redrawn-frame';
  const samples = frameWork([
    mark(0), task(100, 2_000), mark(16_000, redraw),
    mark(32_000), task(32_100, 8_000), task(41_000, 3_000), mark(48_000, redraw),
    mark(64_000), task(64_100, 10_000), task(75_000, 4_000), mark(80_000, redraw),
    task(80_100, 200), mark(96_000),
  ], 1);
  assert.deepEqual(samples, [2, 11, 14]);
});

test('Atlas frame budget includes asynchronous redraws and rendering', () => {
  const mark = (ts, name = 'atlas-perf-frame') => ({ name, cat: 'blink.user_timing', pid: 1, tid: 2, ts });
  const task = (ts, dur, tid = 2) => ({ name: 'RunTask', ph: 'X', pid: 1, tid, ts, dur });
  const samples = frameWork([
    mark(0), mark(16_000), mark(36_000, 'atlas-perf-redrawn-frame'), mark(52_000),
    task(100, 2_000),      // Pan click
    task(14_000, 4_000),   // Tile redraw spanning a frame boundary
    task(18_000, 9_000),   // Sprite redraw
    task(20_000, 1_000),   // Nested work must not be counted twice
    task(27_000, 7_000),   // Main-thread rendering
    task(1_000, 12_000, 3), // Different thread
  ], 1);
  assert.deepEqual(samples, [4, 18]);
  assert.equal(evaluate('atlas-cpu-frame', samples).passed, false);
});

test('Atlas imports its private CA into an isolated Chromium trust database', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'atlas-perf-test-'));
  try {
    const cert = join(directory, 'root.pem');
    await exec('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
      '-subj', '/CN=Atlas fixture CA', '-addext', 'basicConstraints=critical,CA:TRUE',
      '-keyout', join(directory, 'root.key'), '-out', cert]);
    const env = await atlasBrowserEnv(cert, directory);
    assert.equal(env.HOME, directory);
    assert.equal(env.XDG_DATA_HOME, join(directory, '.local', 'share'));
    assert.equal(env.XDG_CONFIG_HOME, join(directory, '.config'));
    assert.equal(env.XDG_CACHE_HOME, join(directory, '.cache'));
    const db = join(directory, '.pki', 'nssdb');
    const { stdout } = await exec('certutil', ['-L', '-d', `sql:${db}`]);
    assert.match(stdout, /^atlas-ca-0\s+C,, *$/m);
    assert.notEqual(process.env.HOME, directory);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test('Atlas frame budget includes rendering after the final redraw in the same frame', () => {
  const mark = (ts, name = 'atlas-perf-frame') => ({ name, cat: 'blink.user_timing', pid: 1, tid: 2, ts });
  const task = (ts, dur) => ({ name: 'RunTask', ph: 'X', pid: 1, tid: 2, ts, dur });
  const samples = frameWork([
    mark(0), mark(16_000), mark(40_000, 'atlas-perf-redrawn-frame'), mark(56_000),
    task(100, 2_000), task(16_100, 1_000), task(17_100, 18_000),
  ], 1);
  assert.deepEqual(samples, [2, 19]);
  assert.equal(evaluate('atlas-cpu-frame', samples).passed, false);
});

function panFixture(t, { width, height, noTilesDuringPan = false, newTile = true, stuck = false, waitForSpawns = false }) {
  const data = {
    floor: 7, x: width / 2, y: height / 2, zoom: 0,
    manifests: [{
      floor: 7, bounds: { min_x: 0, min_y: 0, max_x: width, max_y: height }, levels: [{ z: 0 }],
    }],
  };
  const perf = { drawnTiles: new Set(['first']), visibleTiles: 1, tileDraws: 1, pendingImages: 0 };
  const position = { x: data.x, y: data.y };
  const status = { textContent: JSON.stringify(position) };
  const moves = [];
  const events = [];
  let now = 0;
  let spawnPending = waitForSpawns;
  function frameTask(dur) {
    events.push({ name: 'RunTask', ph: 'X', pid: 1, tid: 2, ts: now - 16_000 + 1, dur });
  }
  function control(axis, delta, max) {
    return { click() {
      const next = stuck ? position[axis] : Math.min(max - 1, Math.max(0, position[axis] + delta));
      if (next !== position[axis]) moves.push([axis, next]);
      position[axis] = next;
      status.textContent = JSON.stringify(position);
      perf.redrawn = true;
      frameTask(2_000);
      if (noTilesDuringPan) {
        perf.visibleTiles = 0;
        perf.pendingImages = 1;
      } else {
        perf.tileDraws++;
      }
    } };
  }
  const elements = {
    atlas: { dataset: { map: JSON.stringify(data) } },
    status, 'tile-status': { textContent: '' },
    east: control('x', 64, width), west: control('x', -64, width),
    south: control('y', 64, height), north: control('y', -64, height),
  };
  globalThis.requestAnimationFrame = callback => setImmediate(callback);
  t.mock.method(globalThis.performance, 'mark', name => {
    events.push({ name, cat: 'blink.user_timing', pid: 1, tid: 2, ts: now });
    now += 16_000;
  });
  const page = {
    async evaluate(fn, arg) {
      return fn(arg);
    },
    async waitForLoadState() {},
    async waitForFunction(predicate, arg) {
      if (noTilesDuringPan) assert.equal(predicate(arg), false);
      perf.pendingImages = 0;
      perf.visibleTiles = 1;
      if (newTile) perf.drawnTiles.add('loaded-during-pan');
      if (waitForSpawns) {
        assert.equal(predicate(arg), false);
        spawnPending = false;
      }
      if (!predicate(arg)) throw new Error('Atlas tiles did not complete');
      if (noTilesDuringPan || waitForSpawns) {
        requestAnimationFrame(() => {
          perf.redrawn = true;
          frameTask(waitForSpawns ? 7_000 : 2_000);
        });
      }
    },
  };
  const cdp = new EventEmitter();
  cdp.send = async name => {
    if (name === 'Tracing.end') {
      perf.sampling = false;
      cdp.emit('Tracing.dataCollected', { value: events });
      cdp.emit('Tracing.tracingComplete');
    }
  };
  globalThis.window = { atlasPerf: perf };
  globalThis.document = {
    getElementById: id => elements[id],
    querySelector: selector => selector === '.spawn-panel ul[aria-busy="true"]' && spawnPending,
  };
  t.after(() => {
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.requestAnimationFrame;
  });
  return { page, cdp, moves, resetPosition() { Object.assign(position, { x: data.x, y: data.y }); } };
}

test('Atlas samples 100 actual moves on a floor with clamped edges', async t => {
  const { page, cdp, moves } = panFixture(t, { width: 2048, height: 1024 });
  const samples = await measurePan(page, cdp, 100, false);
  assert.equal(moves.length, 100);
  assert.deepEqual(samples, Array(100).fill(2));
});

test('Atlas rejects stationary input even when a cached tile redraws', async t => {
  const { page, cdp } = panFixture(t, { width: 256, height: 256, stuck: true });
  await assert.rejects(measurePan(page, cdp, 3, true), /did not move/);
});

test('Atlas waits for a newly exposed tile after blank pan frames', async t => {
  const { page, cdp, moves } = panFixture(t, { width: 2048, height: 1024, noTilesDuringPan: true });
  assert.deepEqual(await measurePan(page, cdp, 3, false), [2, 2, 2, 2]);
  assert.equal(moves.length, 3);
});

test('Atlas keeps tracing through the debounced spawn redraw', async t => {
  const { page, cdp } = panFixture(t, { width: 2048, height: 1024, waitForSpawns: true });
  assert.deepEqual(await measurePan(page, cdp, 3, false), [2, 2, 2, 7]);
});

test('Atlas single-tile wiring succeeds while launch pan still requires a new tile', async t => {
  const { page, cdp, resetPosition } = panFixture(t, { width: 256, height: 256, newTile: false });
  assert.deepEqual(await measurePan(page, cdp, 3, true), [2, 2, 2]);
  resetPosition();
  await assert.rejects(measurePan(page, cdp, 3, false), /tiles did not complete/);
});

test('Atlas pan failure produces a CPU error alongside completed cold trials', async t => {
  const { page, cdp } = panFixture(t, { width: 256, height: 256, newTile: false });
  const atlas = await atlasPanResult([25, 30, 35], page, cdp, 3, false);
  assert.ok(atlas.panError);
  assert.deepEqual(atlas.cpuFrames, []);
  assert.equal(evaluate('atlas-first-frame', atlas.firstFrames).observed.count, 3);
  assert.equal(evaluate('atlas-first-frame', atlas.firstFrames).passed, true);
});

test('Atlas pan reverses at a clamped edge and rejects stationary redraws', async () => {
  const status = { textContent: '0' };
  let x = 0;
  let stationary = false;
  const controls = {
    east: { click() { if (!stationary) status.textContent = String(x = Math.min(x + 64, 1)); } },
    west: { click() { if (!stationary) status.textContent = String(x = Math.max(x - 64, 0)); } },
  };
  const view = { dataset: { map: JSON.stringify({
    manifests: [{ floor: 7, levels: [{ z: 0 }], tiles: [{ path: '0/0/0.webp' }, { path: '0/1/0.webp' }],
      bounds: { min_x: 0, max_x: 2, min_y: 0, max_y: 1 } }],
    floor: 7, zoom: 0, x: 0, y: 0,
  }) } };
  const originals = {
    window: globalThis.window, document: globalThis.document, requestAnimationFrame: globalThis.requestAnimationFrame,
  };
  Object.assign(globalThis, {
    window: { atlasPerf: { drawnTiles: new Set() } },
    document: { getElementById: id => ({ atlas: view, status, ...controls })[id] },
    requestAnimationFrame: callback => queueMicrotask(() => {
      if (window.atlasPerf.sampling || x === 0) callback();
    }),
  });
  let marks = 0;
  const mark = performance.mark;
  performance.mark = () => {
    if (++marks === 5) window.atlasPerf.sampling = false;
  };
  try {
    const data = JSON.parse(view.dataset.map);
    const route = panDirections(data.manifests[0], data, 4);
    await panFrames({ route });
    assert.equal(x, 0);
    stationary = true;
    await assert.rejects(panFrames({ route }), /did not move/);
  } finally {
    performance.mark = mark;
    Object.assign(globalThis, originals);
  }
});

test('Atlas pan failure preserves completed cold measurements', async () => {
  const result = await measurePanResult(async () => { throw new Error('single tile'); });
  const records = [];
  recordAtlas((...args) => records.push(args), { firstFrames: [100, 120, 110], ...result });
  assert.deepEqual(records[0], ['atlas-first-frame', 'overview-en', [100, 120, 110]]);
  assert.deepEqual(records[1].slice(0, 3), ['atlas-cpu-frame', 'pan-en', []]);
  assert.match(records[1][4], /newly drawn tile/);
});

test('Atlas measures late redraw and rendering as separate frame intervals', () => {
  const events = [];
  for (let index = 0; index <= 112; index++) {
    const ts = index * 16_000;
    const redraw = index > 100;
    events.push({ name: redraw ? 'atlas-perf-redrawn-frame' : 'atlas-perf-frame',
      cat: 'blink.user_timing', pid: 1, tid: 2, ts });
    if (index > 0) {
      events.push({ name: 'RunTask', ph: 'X', pid: 1, tid: 2, ts: ts - 15_000, dur: 6_000 });
      events.push({ name: 'RunTask', ph: 'X', pid: 1, tid: 2, ts: ts - 4_000, dur: 3_000 });
    }
  }
  const samples = frameWork(events, 100);
  assert.deepEqual(samples, Array(112).fill(9));
  assert.equal(evaluate('atlas-cpu-frame', samples).passed, true);
});
