import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import https from 'node:https';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { clientId } from './gameapi-stack.mjs';
import { probeStatus } from './support/probe-status.mjs';

// `origin` names a TLS edge that the caller runs in front of the portal, `binary` replaces the
// portal binary, and `worker` also starts the worker.
export async function withGatewayHarness({ steps, worldId, channelId, locale, origin: edgeOrigin, binary, worker = false }, check) {
  const names = ['HTTP', 'INTERNAL', 'ADMISSION', 'GATEWAY'];
  const reservations = names.map(() => createServer());
  let ports;
  try {
    ports = await Promise.all(reservations.map(async server => {
      server.listen(0, '127.0.0.1');
      await once(server, 'listening');
      return String(server.address().port);
    }));
  } finally {
    await Promise.all(reservations.map(server => new Promise(resolve => server.close(resolve))));
  }

  const origin = edgeOrigin ?? `http://127.0.0.1:${ports[0]}`;
  const callback = `${origin}/${locale}/`;
  const scratch = await mkdtemp(path.join(tmpdir(), 'portal-e2e-gateway-'));
  try {
    const plan = path.join(scratch, 'plan.json');
    await writeFile(plan, JSON.stringify({ steps }), { mode: 0o600 });
    // The browser runner exports the main stack's flags. Start from the harness defaults.
    const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
      !/^(OTERYN_|PORTAL_|GAME_AUTH_|GATEWAY_|PLAYERDATA_|PRODUCTS_|APP_ENV$)/.test(name) ||
      /^PORTAL_E2E_(ADMIN_DATABASE_URL|BINARY|LLVM_BINARY|LLVM_PROFILES)$/.test(name)));
    const child = spawn(process.execPath, [
      fileURLToPath(new URL('./harness.mjs', import.meta.url)), '--gateway-login', '--seed-plan', plan,
      ...worker ? ['--with-worker'] : [],
    ], {
      env: {
        ...env,
        ...(binary && { PORTAL_E2E_BINARY: binary }),
        ...Object.fromEntries(names.map((name, i) => [`PORTAL_E2E_${name}_PORT`, ports[i]])),
        PORTAL_E2E_OUT: path.join(scratch, 'harness'),
        PORTAL_E2E_KEEP_DATABASE: '0',
        PORTAL_E2E_BROWSER_HTTPS_PORT: '',
        PORTAL_E2E_NATIVE_SCOPES: JSON.stringify([`${worldId}/${channelId}`]),
        OTERYN_ENV: 'testing',
        OTERYN_PUBLIC_ORIGIN: origin,
        OTERYN_ACCOUNT_LOGIN: 'true',
        OTERYN_ACCOUNT_PASSKEYS: 'false',
        OTERYN_ADMIN_PANEL: 'false',
        OTERYN_LCFA_ENABLED: 'true',
        PORTAL_GAME_RESTORE_NOTICE_ENABLED: 'false',
        PORTAL_GAME_TICKETS_ENABLED: 'true',
        PORTAL_NATIVE_ADMISSIONS_ENABLED: 'true',
        PORTAL_OAUTH_CONFIG: JSON.stringify({
          enabled: true, clients: [{ client_id: clientId, redirect_uris: [callback] }],
        }),
      },
      stdio: ['ignore', 'pipe', 'inherit', 'ipc'],
    });
    const closed = new Promise(resolve => child.once('close', code => resolve(code)));
    const lines = createInterface({ input: child.stdout });
    let exitCode;
    try {
      const [line] = await Promise.race([
        once(lines, 'line', { signal: AbortSignal.timeout(120_000) }),
        closed.then(code => { throw new Error(`Gateway harness exited during startup (${code})`); }),
      ]);
      await check({ origin, callback, report: JSON.parse(line) });
    } finally {
      lines.close();
      if (child.exitCode === null && child.signalCode === null) child.kill('SIGTERM');
      exitCode = await closed;
    }
    if (exitCode !== 0) throw new Error(`Gateway harness exited (${exitCode})`);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
}

export async function publishGatewayFixture(report, identity, route, payload) {
  const client = report.clients[identity];
  const [ca, cert, key] = await Promise.all([report.caFile, client.cert, client.key].map(file => readFile(file)));
  const { hostname, port } = new URL(report.baseUrls.internal);
  const body = JSON.stringify(payload);
  const status = await probeStatus(https.request, {
    hostname, port, path: `/internal/v1/game-auth/${route}`, method: 'POST',
    ca, cert, key, servername: report.internalServerName, minVersion: 'TLSv1.3',
    headers: { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) },
  }, AbortSignal.timeout(10_000), body);
  if (status !== 200) throw new Error(`Fixture publication ${route} returned HTTP ${status}`);
}
