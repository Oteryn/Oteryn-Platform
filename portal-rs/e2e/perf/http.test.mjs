import assert from 'node:assert/strict';
import test from 'node:test';
import { spawnSync } from 'node:child_process';
import { transport } from './http.mjs';
import { validate } from './run.mjs';

test('HTTPS agent enforces certificate checks even with an insecure environment', () => {
  // Run in a child so the insecure environment never leaks into this process.
  const script = `
    const { transport } = await import(${JSON.stringify(new URL('./http.mjs', import.meta.url).href)});
    const { agent } = await transport({ origin: 'https://portal.example' });
    try { process.stdout.write(String(agent.options.rejectUnauthorized)); } finally { agent.destroy(); }
  `;
  const child = spawnSync(process.execPath, ['--input-type=module', '-e', script], {
    env: { ...process.env, NODE_TLS_REJECT_UNAUTHORIZED: '0' },
    encoding: 'utf8',
  });
  assert.equal(child.status, 0, child.stderr);
  assert.equal(child.stdout, 'true');
});

test('gateway fixtures reject aliases of the same normalized origin', () => {
  const config = {
    httpSamplesPerRoute: 100, coldTrials: 3, frames: 100, buildTrials: 3,
    publicRps: 1, toolsRps: 1, expectedInternalRps: 1, gatewayRps: 1,
    fixtureRevision: 'test', referenceMachine: 'test', goRevision: 'test', contentChange: 'test',
    build: { prepare: ['test'], measure: ['test'] },
    internal: { target: { certFile: 'test', keyFile: 'test' },
      routes: [{ path: '/internal/v1/test', status: 200, contains: 'test' }] },
    gateway: { target: { origin: 'https://gateway.example:443' }, goTarget: { origin: 'https://GATEWAY.example/' },
      routes: [{ path: '/v1/login', method: 'POST', bodiesFile: 'test', status: 200, contains: 'test' }] },
  };
  assert.throws(() => validate(config), /matched gateway login fixtures/);
  config.gateway.goTarget.origin = 'https://go.example';
  assert.doesNotThrow(() => validate(config));
});
