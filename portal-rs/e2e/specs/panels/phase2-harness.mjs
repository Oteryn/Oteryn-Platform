import {writeFile} from 'node:fs/promises';
import {resolve, join} from 'node:path';
import {startStaffConsoleHarness} from '../../admin-agent.mjs';

// Keep the phase-2 allowlist local to this disposable staff harness. The
// disabled case removes the console flag from the launched process entirely.
export async function startPhase2Harness(directory, operations, enabled = true, extraEnv = {}) {
  const binary = process.env.PORTAL_E2E_BINARY;
  if (!binary) throw new Error('The browser launcher must set PORTAL_E2E_BINARY');
  const wrapper = join(directory, 'portal.mjs');
  await writeFile(wrapper, `#!${process.execPath}
import {spawn} from 'node:child_process';
const env = {...process.env, ...${JSON.stringify(extraEnv)}};
${enabled
    ? `env.PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS = ${JSON.stringify(JSON.stringify(operations))};`
    : 'delete env.OTERYN_ADMIN_CONSOLE; delete env.PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS;'}
const child = spawn(${JSON.stringify(resolve(binary))}, process.argv.slice(2), {env, stdio: 'inherit'});
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => child.kill(signal));
child.on('exit', code => process.exit(code ?? 1));
`, {mode: 0o700});
  process.env.PORTAL_E2E_BINARY = wrapper;
  try {
    return await startStaffConsoleHarness(process.env.PORTAL_E2E_DATABASE_URL || process.env.OTERYN_DATABASE_URL);
  } finally {
    process.env.PORTAL_E2E_BINARY = binary;
  }
}
