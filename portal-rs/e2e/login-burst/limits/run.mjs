// Runs the login burst on one build with several limits in turns, on one machine.
// Measurement branch only, never merged.
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { markdown, perLogin } from './report.mjs';

const started = Date.now();
const minutes = () => (Date.now() - started) / 60_000;
// The job stops after 60 minutes, and its set-up takes some of them.
const lastMinute = 54;
const small = [{ players: 200, first: 0 }, { players: 500, first: 200 }];
const sizes = { warmUp: [{ players: 50, first: 0 }], small, large: [...small, { players: 1000, first: 0 }] };
const configurations = {
  A: { name: 'A base', pool: 16, slots: 64 },
  B: { name: 'B pool 48', pool: 48, slots: 64 },
  C: { name: 'C slots 512', pool: 16, slots: 512 },
  D: { name: 'D both', pool: 48, slots: 512 },
  S: { name: 'S statements', pool: 16, slots: 64, durable: true, statements: true },
  P: { name: 'P statements and samples', pool: 16, slots: 64, durable: true, statements: true, perf: true },
};
const order = [['S', 'warmUp'], ['S', 'small'], ['P', 'small'], ['P', 'small'], ['S', 'small']];
const e2e = path.resolve(import.meta.dirname, '../..');
const cpus = os.cpus().length;
const server = 'portal-rs-e2e-pg';
const durable = 'login-limits-durable-pg';

const redact = text => text
  .replace(/postgres(ql)?:\/\/[^\s"']+/g, 'postgres://REDACTED')
  .replace(/\b[a-f0-9]{64}\b/gi, 'REDACTED');
const docker = (args, options = {}) => execFileSync('docker', args, { encoding: 'utf8', stdio: ['pipe', 'pipe', 'inherit'], ...options });

async function ready(name) {
  for (let attempt = 0; attempt < 60; attempt += 1) {
    if (spawnSync('docker', ['exec', name, 'pg_isready', '-h', '127.0.0.1'], { stdio: 'ignore' }).status === 0) return;
    await delay(1000);
  }
  throw new Error(`${name} did not start`);
}

// The same server with the durability settings of a production database.
async function createDurable() {
  const { Config } = JSON.parse(docker(['inspect', server]))[0];
  const settings = Object.fromEntries(Config.Env.filter(value => value.startsWith('POSTGRES_')).map(value => [value.slice(0, value.indexOf('=')), value.slice(value.indexOf('=') + 1)]));
  docker(['run', '-d', '--name', durable, '-p', '127.0.0.1:5433:5432', ...Object.keys(settings).flatMap(name => ['-e', name]), Config.Image, '-c', 'max_connections=200', '-c', 'shared_preload_libraries=pg_stat_statements', '-c', 'pg_stat_statements.track_planning=on', '-c', 'pg_stat_statements.track=all', '-c', 'track_io_timing=on'],
    { env: { ...process.env, ...settings } });
  await ready(durable);
}

// The statement of the budget alone: what one row can take, with nothing else on the machine.
function rowRate(name) {
  const key = client => `decode(lpad(${client}, 64, '0'), 'hex')`;
  const statement = client => `INSERT INTO budgets (credential_hash, window_start, requests) VALUES (${key(client)}, clock_timestamp(), 1) ON CONFLICT (credential_hash) DO UPDATE SET requests = CASE WHEN budgets.window_start <= clock_timestamp() - interval '60 seconds' THEN 1 ELSE budgets.requests + 1 END, window_start = CASE WHEN budgets.window_start <= clock_timestamp() - interval '60 seconds' THEN clock_timestamp() ELSE budgets.window_start END RETURNING requests;\n`;
  const run = (args, input) => docker(['exec', '-i', name, ...args], { input });
  const psql = text => run(['sh', '-c', 'psql -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB"'], text);
  psql('CREATE TABLE IF NOT EXISTS budgets (credential_hash bytea PRIMARY KEY CHECK (octet_length(credential_hash) = 32), window_start timestamptz NOT NULL, requests bigint NOT NULL CHECK (requests > 0));');
  run(['sh', '-c', 'cat > /tmp/same.sql'], statement("'1'"));
  run(['sh', '-c', 'cat > /tmp/own.sql'], statement("(:client_id + 1)::text"));
  for (const [file, clients] of [['same', 1], ['same', 16], ['same', 48], ['own', 1], ['own', 16]]) {
    const output = run(['sh', '-c', `pgbench -n -M prepared -f /tmp/${file}.sql -c ${clients} -j 2 -T 5 -U "$POSTGRES_USER" "$POSTGRES_DB"`], '');
    const value = pattern => Number(pattern.exec(output)?.[1]);
    console.log(`row-rate ${JSON.stringify({ server: name === durable ? 'durable' : 'not durable', row: file, clients, perSecond: value(/tps = ([\d.]+)/), latencyMs: value(/latency average = ([\d.]+)/) })}`);
  }
}

async function runOnce(configuration, size) {
  const scratch = mkdtempSync(path.join(os.tmpdir(), 's-'));
  const counters = path.join(scratch, 'counters');
  mkdirSync(counters, { mode: 0o700 });
  const admin = new URL(process.env.PORTAL_E2E_ADMIN_DATABASE_URL);
  if (configuration.durable) admin.port = '5433';
  const child = spawn(process.execPath, [
    'node_modules/@playwright/test/cli.js', 'test', '--config', 'login-burst/playwright.config.mjs',
    '--reporter=list', '--output', path.join(e2e, 'test-results/login-burst'),
  ], {
    cwd: e2e, stdio: ['ignore', 'pipe', 'inherit'],
    env: {
      ...process.env, TMPDIR: scratch, PORTAL_E2E_CHROMIUM_HOME: scratch, PORTAL_E2E_KEEP_LOGS: '1', GITHUB_STEP_SUMMARY: '',
      PORTAL_E2E_ADMIN_DATABASE_URL: admin.href, PORTAL_E2E_BURST_BUILD: 'release settings, measurement counters',
      PORTAL_E2E_BURST_LIMITS: JSON.stringify({ pool: configuration.pool, slots: configuration.slots, sizes: sizes[size], counters, statements: configuration.statements, perf: configuration.perf }),
    },
  });
  let output = '';
  child.stdout.setEncoding('utf8').on('data', text => { output += text; });
  const code = await new Promise(resolve => child.once('close', resolve));
  const line = output.split('\n').find(text => text.startsWith('login-burst.json '));
  const result = line && JSON.parse(line.slice('login-burst.json '.length));
  if (code !== 0 || result?.bursts.length !== sizes[size].length * 2) {
    console.log(redact(output.split('\n').filter(text => !text.startsWith('login-burst.json ')).slice(-60).join('\n')));
    for (const entry of readdirSync(scratch, { recursive: true, withFileTypes: true })) {
      if (!entry.isFile() || !entry.name.endsWith('.log')) continue;
      console.log(`== ${entry.name}\n${redact(readFileSync(path.join(entry.parentPath, entry.name), 'utf8').trimEnd().split('\n').slice(-25).join('\n'))}`);
    }
  }
  rmSync(scratch, { recursive: true, force: true });
  return { code, result };
}

console.log(`host: ${os.cpus()[0]?.model}, ${cpus} CPUs, ${Math.round(os.totalmem() / 1e6)} MB, node ${process.version}`);
// The kernel lets every user sample on this machine for the length of the job.
const perfReady = spawnSync('bash', ['-c', 'sudo apt-get update -qq && sudo apt-get install -y -qq linux-tools-common "linux-tools-$(uname -r)" >/dev/null; sudo perf version'], { encoding: 'utf8' });
console.log(`perf: ${perfReady.stdout} ${perfReady.stderr.slice(-600)}`);
await createDurable();
docker(['stop', durable]);

const runs = [];
const longest = {};
let broken = 0;
for (const [index, [name, size]] of order.entries()) {
  const configuration = configurations[name];
  // A size that has not run yet is taken as six minutes at most.
  if (minutes() + (size === 'warmUp' ? 0 : longest[size] ?? longest.large ?? 6) > lastMinute) {
    console.log(`Stopped before run ${index} of ${order.length - 1}: ${minutes().toFixed(1)} minutes used`);
    break;
  }
  if (configuration.durable) {
    docker(['start', durable]);
    await ready(durable);
  }
  const from = minutes();
  const { code, result } = await runOnce(configuration, size);
  if (configuration.durable) docker(['stop', durable]);
  longest[size] = Math.max(longest[size] ?? 0, minutes() - from);
  if (!result?.bursts.length) {
    console.log(`run ${index} ${configuration.name}: exit ${code} without a result ${redact(JSON.stringify(result?.violations ?? []))}`);
    process.exitCode = 1;
    broken += 1;
    // Two runs without a number mean that the set-up is wrong, not the luck of one run.
    if (broken === 2) break;
    continue;
  }
  const run = {
    index, name: configuration.name, size, warmUp: size === 'warmUp', exit: code, seconds: Math.round((minutes() - from) * 60),
    violations: result.violations, phaseSeconds: result.phaseSeconds, bursts: result.bursts.map(burst => perLogin(burst, cpus)),
  };
  if (run.bursts.some(({ settings }) => settings?.pool !== configuration.pool || settings?.slots !== configuration.slots || settings?.build !== process.env.GITHUB_SHA)) {
    run.invalid = 'the counters do not show these settings';
    process.exitCode = 1;
  }
  runs.push(run);
  // Every run is complete in the log at once; a stopped job keeps what it has.
  console.log(`limits-run ${redact(JSON.stringify(run))}`);
  for (const burst of result.bursts) for (const row of burst.statements ?? []) console.log(`statement ${index} ${burst.path} ${burst.players} ${redact(JSON.stringify(row))}`);
  for (const burst of result.bursts) if (burst.perf) console.log(`perf ${index} ${burst.path} ${burst.players}\n${redact(burst.perf)}\nperf-end`);
}
console.log(markdown(runs));
