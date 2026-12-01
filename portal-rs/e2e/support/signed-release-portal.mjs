import { execFile, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { expect } from '../fixtures.mjs';
import { allocateDisposableDatabase } from '../disposable-postgres.mjs';
import { localPostgresUrl } from '../postgres-url.mjs';

const run = promisify(execFile);

export const fixture = fileURLToPath(new URL('../../crates/downloads/tests/fixtures/origin-v1/stable/', import.meta.url));
export const policy = path.join(fixture, 'policy-v1.json');

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

// Use a fresh local database per project so each publishes the same offline-signed
// fixture once. Inject its public root through the normal operator configuration.
export async function withReleasePortal(work) {
  const adminURL = localPostgresUrl(process.env.PORTAL_E2E_ADMIN_DATABASE_URL);
  const name = 'portal_e2e_gap54_' + randomBytes(6).toString('hex');
  const previous = process.env.PORTAL_E2E_DATABASE_URL;
  let release;
  let proxy;
  let server;
  try {
    const allocation = await allocateDisposableDatabase(adminURL, name);
    release = allocation.release;
    const { url } = allocation;
    process.env.PORTAL_E2E_DATABASE_URL = url.href;

    const reservation = net.createServer();
    const backend = await listen(reservation);
    await promisify(reservation.close.bind(reservation))();
    const scratch = path.dirname(process.env.SSL_CERT_FILE);
    proxy = https.createServer({
      key: readFileSync(path.join(scratch, 'key.pem')),
      cert: readFileSync(path.join(scratch, 'cert.pem')),
    }, (request, response) => {
      const upstream = http.request({
        hostname: '127.0.0.1', port: backend, path: request.url,
        method: request.method, headers: request.headers,
      }, reply => {
        response.writeHead(reply.statusCode, reply.headers);
        reply.pipe(response);
      });
      upstream.on('error', () => { response.writeHead(502); response.end(); });
      request.pipe(upstream);
    });
    const port = await listen(proxy);
    const origin = `https://localhost:${port}`;
    const env = {
      OTERYN_ENV: 'testing',
      OTERYN_DATABASE_URL: url.href,
      OTERYN_BIND: `127.0.0.1:${backend}`,
      OTERYN_ADMIN_PANEL: 'true',
      OTERYN_ADMIN_HOST: `localhost:${port}`,
      OTERYN_PUBLIC_ORIGIN: origin,
      OTERYN_ACCOUNT_LOGIN: 'true',
      OTERYN_ACCOUNT_MFA: 'true',
      OTERYN_ACCOUNT_CREDENTIALS: 'true',
      OTERYN_MFA_KEY: process.env.OTERYN_MFA_KEY,
      OTERYN_NOTIFY_UNSUBSCRIBE_KEY: process.env.OTERYN_NOTIFY_UNSUBSCRIBE_KEY,
      OTERYN_NOTIFY_UNSUBSCRIBE_URL: `${origin}/en/unsubscribe`,
      OTERYN_STATIC_DIR: process.env.OTERYN_STATIC_DIR,
      OTERYN_DOWNLOADS_ENABLED: 'true',
      OTERYN_DOWNLOADS_ROOT_STABLE: path.join(fixture, 'metadata', '1.root.json'),
      OTERYN_DOWNLOADS_ROOT_BETA: policy,
      OTERYN_WORLD_ADMIN: 'true',
      PORTAL_NATIVE_ADMISSION_BIND: '127.0.0.1:0',
    };
    for (const suffix of ['FILE', 'SHA256', 'SOURCE_REVISION', 'AUTHORITY_EPOCH',
      'RULESET_ID', 'PROFILE_ID', 'SNAPSHOT_ID']) {
      const key = 'OTERYN_WORLD_CATALOG_' + suffix;
      if (process.env[key]) env[key] = process.env[key];
    }
    const binary = process.env.PORTAL_E2E_BINARY;
    await run(binary, ['migrate'], { env }).catch(error => {
      throw new Error(`Release test migrations failed (exit ${error.code})`);
    });
    server = spawn(binary, ['serve'], { env, stdio: 'ignore' });
    await expect.poll(async () => (await fetch(`http://127.0.0.1:${backend}/readyz`)
      .catch(() => null))?.status, { timeout: 20_000 }).toBe(200);
    expect(env.OTERYN_WORLD_CATALOG_SNAPSHOT_ID, 'local catalog fixture').toMatch(/^sha256:[a-f0-9]{64}$/);
    await work(origin, env.OTERYN_WORLD_CATALOG_SNAPSHOT_ID);
  } finally {
    try {
      if (server && server.exitCode === null && server.signalCode === null) {
        const stopped = once(server, 'exit');
        server.kill('SIGINT');
        await stopped;
      }
      if (proxy) {
        proxy.closeAllConnections();
        await promisify(proxy.close.bind(proxy))();
      }
    } finally {
      if (previous === undefined) delete process.env.PORTAL_E2E_DATABASE_URL;
      else process.env.PORTAL_E2E_DATABASE_URL = previous;
      await release?.();
    }
  }
}
