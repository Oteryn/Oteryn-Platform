import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { expect } from '../fixtures.mjs';
import { portal } from './fixtures.mjs';

export const contracts = path.resolve(portal, '../docs/contracts/fixtures');
export const store = '/internal/v1/products-entitlements/store';
export const issuer = 'OTERYN_PLATFORM_STORE_AUTHORITY';
export const storeAuthority = 'oteryn-game/store-consumer';
const storeIdentity = 'store.money.e2e.oteryn.test';

export function storeFixture(name, contract = 'store-wire-v1') {
  return JSON.parse(readFileSync(path.join(contracts, contract, name), 'utf8'));
}

export function privateStoreClient() {
  expect(process.env.PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY).toBe(storeIdentity);
  expect(process.env.PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY).toBe(storeAuthority);
  const origin = new URL(`https://${process.env.OTERYN_INTERNAL_TLS_BIND}`);
  expect(origin.hostname).toBe('127.0.0.1');
  const ca = process.env.OTERYN_INTERNAL_TLS_CLIENT_CA_FILE;
  const directory = mkdtempSync(path.join(os.tmpdir(), 'portal-e2e-money-store-'));
  let agent;
  try {
    const key = path.join(directory, 'client.key');
    const csr = path.join(directory, 'client.csr');
    const cert = path.join(directory, 'client.pem');
    const extensions = path.join(directory, 'client.ext');
    writeFileSync(extensions, `subjectAltName=DNS:${storeIdentity}\nextendedKeyUsage=clientAuth\n`);
    execFileSync('openssl', ['req', '-new', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
      '-nodes', '-keyout', key, '-out', csr, '-subj', `/CN=${storeIdentity}`], { stdio: 'ignore' });
    execFileSync('openssl', ['x509', '-req', '-in', csr, '-CA', ca,
      '-CAkey', path.join(path.dirname(ca), 'ca-key.pem'), '-set_serial', `0x${randomUUID().replaceAll('-', '')}`,
      '-out', cert, '-days', '1', '-extfile', extensions], { stdio: 'ignore' });
    agent = new https.Agent({ ca: readFileSync(ca), key: readFileSync(key), cert: readFileSync(cert),
      servername: 'localhost', minVersion: 'TLSv1.3' });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
  function send(route, payload, answer) {
    const body = JSON.stringify(payload);
    return new Promise((resolve, reject) => {
      const request = https.request(new URL(store + route, origin), {
        agent,
        method: 'POST',
        headers: { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) },
      }, response => answer(response, resolve, reject));
      request.on('error', reject);
      request.setTimeout(15_000, () => request.destroy(new Error('Store mTLS request timed out')));
      request.end(body);
    });
  }
  return {
    close: () => agent.destroy(),
    post: (route, payload) => send(route, payload, (response, resolve, reject) => {
      const chunks = [];
      response.on('data', chunk => chunks.push(chunk));
      response.on('error', reject);
      response.on('end', () => resolve({ status: response.statusCode, body: Buffer.concat(chunks) }));
    }),
    // The Platform has decided when its headers arrive. The connection drops before
    // the body is read, so the caller learns nothing about the decision.
    lose: (route, payload) => send(route, payload, (response, resolve) => {
      response.on('error', () => {});
      response.destroy();
      resolve();
    }),
  };
}
