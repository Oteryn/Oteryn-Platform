import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { atlasBrowserEnv, frameWork } from './atlas.mjs';
import { evaluate } from './evaluate.mjs';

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
    const db = join(directory, '.pki', 'nssdb');
    const { stdout } = await exec('certutil', ['-L', '-d', `sql:${db}`]);
    assert.match(stdout, /^atlas-ca-0\s+C,, *$/m);
    assert.notEqual(process.env.HOME, directory);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
