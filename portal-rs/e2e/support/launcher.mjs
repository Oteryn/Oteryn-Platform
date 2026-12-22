// Shared by the suite runners: starts a stack launcher (local.mjs, harness.mjs or a script
// around them), waits until it answers, and runs commands that SIGINT and SIGTERM stop.
import { spawn } from 'node:child_process';
import { closeSync, openSync, readFileSync } from 'node:fs';
import https from 'node:https';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const e2e = path.resolve(import.meta.dirname, '..');
const startMs = 180_000;
const commands = new Set();
let interrupted = false;
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    interrupted = true;
    for (const child of commands) child.kill('SIGINT');
  });
}

function watch(child) {
  const exited = new Promise(resolve => {
    child.once('error', () => resolve(1));
    child.once('exit', code => resolve(code ?? 1));
  });
  return { exited, running: () => child.pid !== undefined && child.exitCode === null && child.signalCode === null };
}

// Runs a Node script to its end and returns its exit code.
export async function runNode(args, env) {
  if (interrupted) throw new Error('interrupted');
  const child = spawn(process.execPath, args, { cwd: e2e, env, stdio: 'inherit' });
  commands.add(child);
  const code = await watch(child).exited;
  commands.delete(child);
  if (interrupted) throw new Error('interrupted');
  return code;
}

// Starts a process with a private log. It runs until stop().
export function startService(command, { env, log }) {
  const [file, ...args] = command;
  const fd = openSync(log, 'w', 0o600);
  const program = file.endsWith('.sh') ? 'bash' : process.execPath;
  const child = spawn(program, [file, ...args], { cwd: e2e, env, stdio: ['ignore', fd, fd] });
  closeSync(fd);
  const { exited, running } = watch(child);
  return {
    pid: child.pid, running,
    async stop() {
      if (running()) child.kill('SIGINT');
      await exited;
    },
  };
}

// Waits until the probe returns a value. A service that stops or stays silent is an error.
export async function whenReady(service, name, probe) {
  for (const deadline = Date.now() + startMs; !interrupted && service.running() && Date.now() < deadline; await delay(500)) {
    const ready = await probe();
    if (ready) return ready;
  }
  throw new Error(interrupted ? 'interrupted' : `${name} did not become ready`);
}

// The browser proxy answers 502 while the portal behind it is down.
export function portalAnswers({ OTERYN_PUBLIC_ORIGIN: origin, SSL_CERT_FILE: ca }) {
  return new Promise(resolve => {
    const request = https.get(new URL('/en', origin), { ca: readFileSync(ca), timeout: 5_000 }, response => {
      response.resume();
      resolve(response.statusCode !== 502);
    });
    request.once('timeout', () => request.destroy());
    request.once('error', () => resolve(false));
  });
}

// local.mjs prints its scratch directory, harness.mjs one JSON report.
function readyFiles(output) {
  const scratch = /^Services starting\. Scratch: (.+)$/m.exec(output)?.[1];
  if (scratch) return { scratch, env: path.join(scratch, 'env.json') };
  const line = output.split('\n').find(text => text.startsWith('{"status":"ready"'));
  if (!line) return undefined;
  const { outputDirectory } = JSON.parse(line);
  return { env: path.join(outputDirectory, 'secrets', 'env.json'), report: path.join(outputDirectory, 'report.json') };
}

export async function startLauncher(command, options) {
  const service = startService(command, options);
  try {
    const files = await whenReady(service, command[0], async () => {
      const ready = readyFiles(readFileSync(options.log, 'utf8'));
      if (!ready) return undefined;
      return ready.report || await portalAnswers(JSON.parse(readFileSync(ready.env, 'utf8'))) ? ready : undefined;
    });
    return { ...service, ...files };
  } catch (error) {
    await service.stop();
    throw error;
  }
}
