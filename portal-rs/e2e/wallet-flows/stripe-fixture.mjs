import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, open, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { expect, test as browserTest } from '../fixtures.mjs';
import { disposableDatabaseUrl } from '../helpers.mjs';
import { startOutboxBrowser } from '../support/outbox-browser.mjs';

async function httpPort() {
  const listener = createServer().listen(0, '127.0.0.1');
  await once(listener, 'listening');
  const { port } = listener.address();
  await new Promise((resolve, reject) => listener.close(error => error ? reject(error) : resolve()));
  return port;
}

export const test = browserTest.extend({
  stripe: [async ({}, use) => {
    const database = disposableDatabaseUrl();
    if (process.env.OTERYN_ENV !== 'testing' || !process.env.PORTAL_E2E_BINARY || !process.env.SSL_CERT_FILE) {
      throw new Error('Run the Stripe wallet specs with the disposable local.mjs launcher');
    }
    const directory = await mkdtemp(path.join(tmpdir(), 'portal-e2e-stripe-wallet-'));
    const merchant = 'acct_e2ewalletfixture';
    const secret = `whsec_${randomBytes(32).toString('hex')}`;
    const apiKey = path.join(directory, 'api-key');
    const webhookKey = path.join(directory, 'webhook-key');
    const children = [];
    let closeBrowser;
    try {
      await writeFile(apiKey, 'sk_test_local_fixture_no_remote_api', { mode: 0o600 });
      await writeFile(webhookKey, secret, { mode: 0o600 });
      const port = await httpPort();
      const caFile = process.env.SSL_CERT_FILE;
      const certDir = path.dirname(caFile);
      const env = {
        ...process.env,
        OTERYN_DATABASE_URL: database,
        OTERYN_BIND: `127.0.0.1:${port}`,
        OTERYN_INTERNAL_TLS_BIND: '127.0.0.1:0',
        OTERYN_NATIVE_TLS_BIND: '127.0.0.1:0',
        PORTAL_NATIVE_ADMISSION_BIND: '127.0.0.1:0',
        PORTAL_COIN_PURCHASES_ENABLED: 'false',
        OTERYN_STRIPE_ENABLED: 'true',
        OTERYN_STRIPE_MERCHANT_ACCOUNT: merchant,
        OTERYN_STRIPE_SECRET_KEY_FILE: apiKey,
        OTERYN_STRIPE_WEBHOOK_SECRET_FILE: webhookKey,
        OTERYN_BAZAAR_TIBIA_FUNDING: 'true',
        // Checkout and the reconciliation worker use the same payments gate.
        OTERYN_REFUNDS_ENABLED: 'false',
        OTERYN_PAYMENTS_ENABLED: 'true',
        OTERYN_COIN_MATURITY_ENABLED: 'true',
      };
      closeBrowser = await startOutboxBrowser({
        upstreamPort: port, caFile, env,
        certificate: { cert: path.join(certDir, 'cert.pem'), key: path.join(certDir, 'key.pem') },
      });
      for (const role of ['serve', 'worker']) {
        const log = await open(path.join(directory, `${role}.log`), 'a', 0o600);
        try {
          // Enable checkout on the web process. The fixture worker processes
          // verified events with its local state and omits remote reconciliation.
          const roleEnv = { ...env, OTERYN_PAYMENTS_ENABLED: role === 'serve' ? 'true' : 'false' };
          const child = spawn(env.PORTAL_E2E_BINARY, [role], { env: roleEnv, stdio: ['ignore', log.fd, log.fd] });
          children.push({ child, closed: once(child, 'close') });
        } finally {
          await log.close();
        }
      }
      await expect.poll(async () => {
        if (children.some(({ child }) => child.exitCode !== null || child.signalCode !== null)) {
          throw new Error(`Stripe profile stopped during startup. Logs: ${directory}`);
        }
        const response = await fetch(`http://127.0.0.1:${port}/healthz`, { signal: AbortSignal.timeout(1000) }).catch(() => null);
        return (await response?.text()) === 'ok';
      }, { timeout: 20_000 }).toBe(true);
      await use({ origin: env.PORTAL_E2E_ORIGIN, merchant, secret });
    } finally {
      await Promise.all(children.map(async ({ child, closed }) => {
        child.kill('SIGTERM');
        await closed;
      }));
      closeBrowser?.();
      // Keep child logs private for diagnoses, removing the per-run signing material.
      await Promise.all([rm(apiKey, { force: true }), rm(webhookKey, { force: true })]);
    }
  }, { scope: 'worker' }],
  baseURL: async ({ stripe }, use) => use(stripe.origin),
});
