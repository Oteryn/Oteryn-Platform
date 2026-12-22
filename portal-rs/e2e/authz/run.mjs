// Prepares the stacks that authz/README.md describes and runs one config on them:
//   node authz/run.mjs all|unavailable|bazaar|gateway [Playwright arguments]
// Needs PORTAL_E2E_ADMIN_DATABASE_URL and an absolute PORTAL_E2E_BINARY; `gateway` also
// needs PORTAL_E2E_AUTHZ_RECOVERY_CUSTODY_BINARY (authz/build-gateway-custody.mjs).
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { portalAnswers, runNode, startLauncher, startService, whenReady } from '../support/launcher.mjs';

const profiles = {
  all: { config: 'all', browser: 'isolated', harness: true },
  unavailable: { config: 'checkout-unavailable', browser: 'isolated', env: { PORTAL_E2E_AUTHZ_UNAVAILABLE: '1' } },
  bazaar: { config: 'bazaar', browser: 'producers' },
  gateway: { config: 'gateway-credentials', harness: true },
};
const [name, ...args] = process.argv.slice(2);
const profile = profiles[name];
if (!profile) throw new Error(`Name one of ${Object.keys(profiles).join(', ')}`);

const scratch = mkdtempSync(path.join(tmpdir(), 'authz-'));
const env = { ...process.env, ...profile.env };
const services = [];

async function startBrowser() {
  const local = path.join(scratch, 'local');
  mkdirSync(local, { mode: 0o700 });
  const launcher = await startLauncher(['local.mjs'], {
    env: { ...env, PORTAL_E2E_SCRATCH: local }, log: path.join(scratch, 'local.log'),
  });
  services.push(launcher);
  const stack = JSON.parse(readFileSync(launcher.env, 'utf8'));
  if (profile.browser === 'producers') {
    env.PORTAL_E2E_AUTHZ_BAZAAR_LAUNCHER_PID = String(launcher.pid);
    env.PORTAL_E2E_BROWSER_NATIVE_ORIGIN = `https://localhost:${new URL(`https://${stack.OTERYN_NATIVE_TLS_BIND}`).port}`;
    return launcher.env;
  }
  // Background writes would change the tables that the refusal checks compare.
  for (const service of ['serve', 'worker']) {
    const pid = Number(readFileSync(path.join(local, `${service}.pid`), 'utf8'));
    process.kill(pid, 'SIGINT');
    await whenReady(launcher, `the stop of ${service}`, () => !existsSync(`/proc/${pid}`));
  }
  const isolated = startService(['authz/serve-isolated.mjs', launcher.env, '18447'], {
    env, log: path.join(scratch, 'serve-isolated.log'),
  });
  services.push(isolated);
  await whenReady(isolated, 'serve-isolated.mjs', () => portalAnswers(stack));
  return launcher.env;
}

async function startHarness() {
  const harness = await startLauncher(['harness.mjs'], {
    env: {
      ...env, PORTAL_E2E_OUT: path.join(scratch, 'harness'),
      PORTAL_E2E_HTTP_PORT: '28080', PORTAL_E2E_INTERNAL_PORT: '28543',
      PORTAL_E2E_ADMISSION_PORT: '28091', PORTAL_E2E_GATEWAY_PORT: '28090',
    },
    log: path.join(scratch, 'harness.log'),
  });
  const children = readFileSync(`/proc/${harness.pid}/task/${harness.pid}/children`, 'utf8').trim().split(/\s+/).map(Number);
  const worker = children.find(pid => readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0')[1] === 'worker');
  process.kill(worker, 'SIGSTOP');
  services.push({
    ...harness,
    async stop() {
      process.kill(worker, 'SIGCONT');
      await harness.stop();
    },
  });
  env.PORTAL_E2E_HARNESS_REPORT = harness.report;
  return harness.env;
}

try {
  const harness = profile.harness && await startHarness();
  const environment = profile.browser ? await startBrowser() : harness;
  process.exitCode = await runNode(
    ['run.mjs', environment, 'test', '--config', `authz/${profile.config}.config.mjs`, ...args], env);
  if (!services.every(service => service.running())) throw new Error('a stack stopped during the run');
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
} finally {
  for (const service of services.reverse()) await service.stop();
  if (process.exitCode) console.error(`Private authz logs: ${scratch}`);
  else rmSync(scratch, { recursive: true, force: true });
}
