import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { atlasBrowserEnv, frameWork, measurePanResult, panFrames } from './atlas.mjs';
import { evaluate } from './evaluate.mjs';
import { recordAtlas } from './run.mjs';

const exec = promisify(execFile);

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
    await panFrames({ frames: 4 });
    assert.equal(x, 0);
    stationary = true;
    await assert.rejects(panFrames({ frames: 4 }), /did not move/);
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
