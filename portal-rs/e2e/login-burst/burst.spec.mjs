// Many players sign in at the same moment, through the real services. See
// docs/testing/PORTAL_LOGIN_BURST.md for what the numbers mean and what they leave out.
import { test, expect } from '@playwright/test';
import { SMTPServer } from 'smtp-server';
import { execFileSync, fork, spawn } from 'node:child_process';
import { once } from 'node:events';
import { copyFileSync, readFileSync, writeFileSync, appendFileSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { clientId } from '../gameapi-stack.mjs';
import { withGatewayHarness } from '../harness-gateway.mjs';
import { password } from '../helpers.mjs';
import { fixtureDatabasePool } from '../local-database.mjs';
import { localPostgresUrl } from '../postgres-url.mjs';
import { mailSinkOptions } from '../support/mail-sink.mjs';
import { uuid7 } from '../support/bazaar-game.mjs';
import { startGame } from './game.mjs';
import { counterDelta } from './limits/report.mjs';
import { now } from './player.mjs';
import { openFileLimit, ownConnections, running, sampleDatabase, sampleProcesses, servicePids } from './sampler.mjs';
import { markdown, summarize, target } from './stats.mjs';

// Undefined leaves the setting out, so the portal uses its own default of 600.
// limits/run.mjs names the settings of one configuration and a directory for the counters.
const limits = process.env.PORTAL_E2E_BURST_LIMITS ? JSON.parse(process.env.PORTAL_E2E_BURST_LIMITS) : undefined;
const budgets = limits ? [{ limit: 2000, setting: '2000' }] : [{ limit: 120, setting: '120' }, { limit: 600, setting: undefined }];
const paths = limits ? ['full', 'returning'] : ['full', 'returning'];
// The first account of each size: only the last burst repeats the accounts of the others.
const sizes = limits?.sizes ?? [{ players: 50, first: 0 }, { players: 200, first: 50 }, { players: 500, first: 250 }, { players: 1000, first: 0 }];
const accounts = Math.max(...sizes.map(size => size.first + size.players));
const generators = 4;
const answerDeadlineMs = 10 * 60_000;
const worldId = '019a0000-0000-7000-8000-00000000e0b1';
const channelId = '019a0000-0000-7000-8000-00000000c0b1';
const route = { worldId, channelId, host: 'game-burst.example.invalid', port: 7172 };

const read = file => readFileSync(new URL(file, import.meta.url), 'utf8');
const round = value => Math.round(value * 100) / 100;

async function freePorts(count) {
  const servers = Array.from({ length: count }, () => createServer().listen(0, '127.0.0.1'));
  await Promise.all(servers.map(server => once(server, 'listening')));
  const ports = servers.map(server => server.address().port);
  await Promise.all(servers.map(server => new Promise(resolve => server.close(resolve))));
  return ports;
}

// The harness passes on only the variables it knows. The deployment sets the others on the
// services, so a launcher adds them; `exec` keeps the process id for the sampling. The worker
// does not start with account login on and no mail server.
function writeLauncher(file, setting, mail, devicePort) {
  const quote = value => `'${value.replaceAll("'", `'\\''`)}'`;
  writeFileSync(file, [
    '#!/bin/sh',
    'export TRUSTED_PROXIES=127.0.0.1',
    'export SSL_CERT_FILE="$OTERYN_INTERNAL_TLS_CLIENT_CA_FILE"',
    'export OTERYN_SMTP_HOST=localhost OTERYN_SMTP_TLS_MODE=implicit',
    `export OTERYN_SMTP_PORT=${mail.port}`,
    `export OTERYN_SMTP_USERNAME=${quote(mail.username)} OTERYN_SMTP_PASSWORD=${quote(mail.password)}`,
    'export OTERYN_SMTP_FROM=portal@local.test OTERYN_MAIL_FROM=portal@local.test',
    ...setting ? [`export PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE=${setting}`] : [],
    ...limits ? [
      `export OTERYN_DATABASE_MAX_CONNECTIONS=${limits.pool} OTERYN_BURST_TLS_SLOTS=${limits.slots}`,
      `export OTERYN_BURST_FILE=${quote(path.join(limits.counters, 'counters'))}`,
      'if [ "$1" = serve ]; then',
      `  export OTERYN_NATIVE_TLS_BIND=127.0.0.1:${devicePort} OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED=true`,
      '  export OTERYN_NATIVE_TLS_CERT_FILE="$OTERYN_INTERNAL_TLS_CERT_FILE" OTERYN_NATIVE_TLS_KEY_FILE="$OTERYN_INTERNAL_TLS_KEY_FILE"',
      '  export OTERYN_NATIVE_DEVICE_PROJECTION_AUTHORITY="$OTERYN_LCFA_SOURCE_AUTHORITY"',
      'fi',
    ] : [],
    `exec ${quote(process.env.PORTAL_E2E_BINARY)} "$@"`, '',
  ].join('\n'), { mode: 0o755 });
}

// Starts a helper process and talks to it with one message at a time.
function helper(file, args = []) {
  const child = fork(new URL(file, import.meta.url), args, {
    execArgv: [], env: { PATH: process.env.PATH, HOME: process.env.HOME },
  });
  const answer = async () => {
    const signal = AbortSignal.timeout(answerDeadlineMs);
    const stop = new AbortController();
    const [message] = await Promise.race([
      once(child, 'message', { signal: AbortSignal.any([signal, stop.signal]) }),
      once(child, 'exit', { signal: stop.signal }).then(() => { throw new Error(`${file} stopped`); }),
    ]).finally(() => stop.abort());
    if (message.type === 'error') throw new Error(`${file} failed: ${message.name} ${message.code ?? ''}`);
    return message;
  };
  return {
    pid: child.pid, answer,
    ask(message) { const answered = answer(); child.send(message); return answered; },
    stop: () => { if (child.connected) child.disconnect(); },
  };
}

// One verified account per player. The seed command makes the first one with a production
// Argon2id hash; the others share that hash, and every sign-in still verifies its password.
async function createPlayers(database, template, secret) {
  const { rows } = await database.query(`INSERT INTO accounts
      (email, email_verified_at, password_hash, status, locale, native_security_generation)
    SELECT 'burst-' || number || '@example.invalid', now(), account.password_hash, account.status, account.locale, account.native_security_generation
    FROM accounts account, generate_series(0, $2::int - 1) number WHERE account.id = $1
    RETURNING id::text, email`, [template, accounts]);
  // A live database has statistics; a fresh one would plan its first reads without them.
  await database.query('ANALYZE accounts');
  const letters = index => [...String(index).padStart(4, '0')].map(digit => String.fromCharCode(97 + Number(digit))).join('');
  return rows.map(row => ({ ...row, index: Number(/\d+/.exec(row.email)[0]) })).sort((a, b) => a.index - b.index)
    .map(({ id, email, index }) => ({ index, email, password: secret, accountId: id, characterId: uuid7(), name: `Burst${letters(index)}` }));
}

// Publishes one Character through the producer and copies its snapshot for the others: the
// producer may send only some hundred a minute.
async function seedCharacters(database, game, players) {
  await game.publishCharacters(players.slice(0, 1));
  const [first, ...others] = players;
  const lists = ['accountId', 'characterId', 'name'].map(name => others.map(player => player[name]));
  await database.query(`INSERT INTO account_character_snapshots
      (account_id, source_authority, projection_epoch, projection_revision, source_observed_at, content_digest)
    SELECT account, source_authority, projection_epoch, projection_revision, source_observed_at, content_digest
    FROM account_character_snapshots, unnest($2::uuid[]) account WHERE account_id = $1`, [first.accountId, lists[0]]);
  await database.query(`INSERT INTO account_characters (account_id, character_id, world_id, name, availability)
    SELECT account, character, $1, name, 'AVAILABLE' FROM unnest($2::uuid[], $3::uuid[], $4::text[]) row (account, character, name)`,
  [worldId, ...lists]);
  await database.query('ANALYZE account_character_snapshots, account_characters');
}

// The services write their counters five times a second, so half a second later a file is complete.
async function readCounters() {
  if (!limits) return {};
  await delay(500);
  return Object.fromEntries(['serve', 'worker', 'gateway'].map(role =>
    [role, JSON.parse(readFileSync(path.join(limits.counters, `counters.${role}`), 'utf8'))]));
}

// Jiffies of the whole host: user, nice, system, idle, iowait, irq, softirq, steal.
const hostTicks = () => readFileSync('/proc/stat', 'utf8').split('\n')[0].trim().split(/\s+/).slice(1, 9).map(Number);
function hostUse(before, after, seconds) {
  const ticks = after.map((value, index) => value - before[index]);
  const all = ticks.reduce((sum, value) => sum + value, 0);
  const busy = all - ticks[3] - ticks[4] - ticks[7];
  return { cpuSeconds: round(busy / 100), busyShare: round(busy / 100 / seconds / os.cpus().length), stealShare: round(ticks[7] / all) };
}

async function measure({ budget, path: kind, players, fleet, database, sampling, groups, game }) {
  const shares = fleet.map((_, share) => players.filter((_, index) => index % fleet.length === share));
  const ready = await Promise.all(fleet.map((process, index) => process.ask({ type: 'load', path: kind, players: shares[index] })));
  // Stands for a minute without logins: every burst starts with a full admission budget.
  await database.query('DELETE FROM native_admission_budgets');
  await delay(2000);
  const countersBefore = await readCounters();
  if (limits?.statements) {
    await database.query('CREATE EXTENSION IF NOT EXISTS pg_stat_statements');
    await database.query('SELECT pg_stat_statements_reset()');
  }
  const walBefore = limits?.statements && (await database.query('SELECT xact_commit::int, xact_rollback::int FROM pg_stat_database WHERE datname = current_database()')).rows[0];
  const data = path.join(os.tmpdir(), 'perf.data');
  const recorder = limits?.perf && spawn('sudo', ['perf', 'record', '-q', '-a', '-e', 'cpu-clock', '-F', '499', '-o', data], { stdio: 'ignore' });
  if (recorder) await delay(1000);
  game.beats();
  const hostBefore = hostTicks();
  const stopDatabase = sampleDatabase(sampling);
  const stopProcesses = sampleProcesses(groups);
  const at = now() + 1000;
  let done, system, samples, hostAfter;
  try {
    done = await Promise.all(fleet.map(process => process.ask({ type: 'go', at })));
  } finally {
    system = stopProcesses();
    hostAfter = hostTicks();
    samples = await stopDatabase();
  }
  let perf;
  if (recorder) {
    execFileSync('sudo', ['pkill', '-INT', '-x', 'perf']);
    if (recorder.exitCode === null) await once(recorder, 'exit');
    const text = (sort, lines) => {
      try {
        return execFileSync('sudo', ['perf', 'report', '--stdio', '-i', data, '--sort', sort, '--percent-limit', '0.1'], { encoding: 'utf8', maxBuffer: 1e9, stdio: ['ignore', 'pipe', 'ignore'] })
          .split('\n').filter(line => /^\s*\d/.test(line)).slice(0, lines).map(line => line.trimEnd().slice(0, 170)).join('\n');
      } catch (error) {
        return `no report: ${error.message.slice(0, 200)}`;
      }
    };
    perf = `${text('comm', 25)}\n--\n${text('comm,dso', 40)}\n--\n${text('comm,dso,symbol', 160)}`;
    execFileSync('sudo', ['rm', '-f', data]);
  }
  let statements;
  if (limits?.statements) {
    await delay(1200);
    const { rows } = await database.query(`SELECT toplevel, calls::int, rows::int, round(total_exec_time::numeric, 2)::float AS exec_ms, round(total_plan_time::numeric, 2)::float AS plan_ms, plans::int, round(wal_bytes)::float AS wal, shared_blks_hit::int AS hits, left(regexp_replace(query, '\\s+', ' ', 'g'), 260) AS query
      FROM pg_stat_statements WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) ORDER BY total_exec_time + total_plan_time DESC`);
    const { rows: [after] } = await database.query('SELECT xact_commit::int, xact_rollback::int FROM pg_stat_database WHERE datname = current_database()');
    const sum = name => round(rows.filter(row => row.toplevel).reduce((total, row) => total + row[name], 0) / players.length);
    statements = [{ total: { commitsPerLogin: round((after.xact_commit - walBefore.xact_commit) / players.length), calls: sum('calls'), execMs: sum('exec_ms'), planMs: sum('plan_ms'), plans: sum('plans'), wal: sum('wal') } }, ...rows.slice(0, 120)];
  }
  const countersAfter = await readCounters();
  const results = done.flatMap(message => message.results);
  const { rows: [counter] } = await database.query('SELECT requests::int FROM native_admission_budgets');
  const { rows: admissions } = await database.query(
    'SELECT attempt_ref::text, account_id::text FROM native_admissions WHERE attempt_ref = ANY($1::uuid[])',
    [results.map(result => result.attemptRef).filter(Boolean)]);
  const load = done.map(message => message.load);
  return {
    ...summarize({
      limit: budget.limit, path: kind, players: players.length, results, admissions,
      counted: counter?.requests ?? 0, preparation: ready.flatMap(message => message.failures),
    }),
    system, database: samples, heartbeats: game.beats(), statements, perf,
    ...limits && {
      counters: Object.fromEntries(Object.keys(countersAfter).map(role => [role, counterDelta(countersBefore[role], countersAfter[role])])),
      // Over the span of the burst, which starts a second after the first sample.
      host: hostUse(hostBefore, hostAfter, Math.max(1, ...results.map(result => result.wholeMs ?? 0)) / 1000),
    },
    load: {
      processes: load.map(process => Object.fromEntries(Object.entries(process).map(([name, value]) => [name, round(value)]))),
      // One busy thread per process is the ceiling. Past this mark part of the time is ours, not the portal's.
      saturated: load.some(process => process.loopDelayP99Ms > 100) ||
        [system.processes.players, system.processes.edge].some(group => group.peakProcessCores > 0.8),
    },
  };
}

async function runStack({ budget, ports: [portalPort, gatewayPort, devicePort], mail, callback, secret, report, result, save }) {
  const phases = {};
  result.phaseSeconds[budget.limit] = phases;
  const timed = async (name, work) => {
    const from = performance.now();
    try {
      return await work();
    } finally {
      phases[name] = round((performance.now() - from) / 1000);
    }
  };
  const url = localPostgresUrl(process.env.PORTAL_E2E_ADMIN_DATABASE_URL);
  url.pathname = `/${report.database}`;
  const database = fixtureDatabasePool(url.href);
  // The pool reports a lost idle connection here; the next query fails by itself.
  database.on('error', () => {});
  database.on('connect', client => client.query(`SET application_name TO '${ownConnections}'`).catch(() => {}));
  const sampling = await database.connect();
  sampling.on('error', () => {});
  const secrets = path.join(report.outputDirectory, 'secrets');
  const services = servicePids(report.pid);
  const port = name => new URL(report.baseUrls[name]).port;
  const edge = helper('edge.mjs', [
    path.join(secrets, 'internal-server.pem'), path.join(secrets, 'internal-server.key'),
    `${portalPort}=${port('public')}`, `${gatewayPort}=${port('gateway')}`,
  ]);
  const fleet = Array.from({ length: generators }, () => helper('players.mjs'));
  const mailSink = new SMTPServer(mailSinkOptions({
    tls: { cert: readFileSync(path.join(secrets, 'internal-server.pem')), key: readFileSync(path.join(secrets, 'internal-server.key')) },
    secure: true, username: mail.username, password: mail.password, messages: [],
  }));
  // A failed delivery is retried by the worker and does not stop the measurement.
  mailSink.on('error', () => {});
  let game;
  try {
    await new Promise((resolve, reject) => {
      mailSink.once('error', reject);
      mailSink.listen(mail.port, '127.0.0.1', resolve);
    });
    const { pids } = await edge.answer();
    const groups = { ...Object.fromEntries(Object.entries(services).map(([role, pid]) => [role, [pid]])), edge: pids, players: fleet.map(({ pid }) => pid) };
    if (!['serve', 'worker', 'gateway'].every(role => groups[role])) throw new Error('A service process is missing');
    // A player holds three connections and the edge two sockets for each of them.
    const openFiles = Object.fromEntries(Object.entries(groups).map(([name, [pid]]) => [name, openFileLimit(pid)]));
    result.openFileLimits[budget.limit] = openFiles;
    if (!(openFiles.edge >= 8 * accounts && openFiles.players >= 8 * accounts)) throw new Error('The open file limit is too low for the load generator');

    game = await startGame(report, route);
    const players = await timed('accounts', () => createPlayers(database, report.seed.player.accountId, secret));
    await timed('characters', () => limits ? seedCharacters(database, game, players) : game.publishCharacters(players));
    const { input } = read('../../crates/gateway/tests/fixtures/go_vectors.jsonl').trim().split('\n')
      .map(line => JSON.parse(line)).find(vector => vector.kind === 'request' && vector.output);
    const stack = {
      portal: `https://localhost:${portalPort}`, gateway: `https://localhost:${gatewayPort}`,
      ...limits && { device: `https://localhost:${devicePort}` },
      ca: readFileSync(report.caFile, 'utf8'), clientId, callback, route, login: JSON.parse(input),
      ticketRequest: read('../../../docs/contracts/fixtures/native-oauth-ticket-v1/ticket-request.json'),
      admissionKey: { kid: report.admissionKey.keyId, x: report.admissionKey.publicKey },
    };
    await Promise.all(fleet.map(process => process.ask({ type: 'setup', stack })));

    let source = 0;
    for (const size of sizes) {
      for (const kind of paths) {
        // Every player of every burst has its own client address, as at the real edge.
        const chosen = players.slice(size.first, size.first + size.players).map(player => {
          source += 1;
          const rest = `${20 + (source >> 16)}.${(source >> 8) & 255}.${source & 255}`;
          return { ...player, address: `10.${rest}`, deviceAddress: `127.${rest}` };
        });
        const burst = await timed(`${kind} ${size.players}`, () =>
          measure({ budget, path: kind, players: chosen, fleet, database, sampling, groups, game }));
        result.bursts.push(burst);
        result.violations.push(...burst.violations.map(text => `budget ${budget.limit}, ${kind}, ${size.players} players: ${text}`));
        save();
        console.log(`budget=${budget.limit} path=${kind} players=${size.players} granted=${burst.granted} refused=${burst.refused} failed=${burst.failed} p95=${burst.wholeMs.p95 ?? '-'}ms`);
        const stopped = Object.entries(services).filter(([, pid]) => !running(pid)).map(([role]) => role);
        if (stopped.length) throw new Error(`Stopped during the burst: ${stopped.join(', ')}`);
      }
    }
  } catch (error) {
    result.violations.push(`budget ${budget.limit}: ${error.message}`);
  } finally {
    game?.stop();
    for (const process of [edge, ...fleet]) process.stop();
    mailSink.close();
    sampling.release();
    await database.end().catch(() => {});
    if (result.violations.length) keepLogs(budget, report);
  }
}

// The harness removes its directory; the suite runner prints these on a failure.
function keepLogs(budget, report) {
  const directory = path.join(os.tmpdir(), `login-burst-${budget.limit}`);
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  for (const [role, file] of Object.entries(report.logs)) copyFileSync(file, path.join(directory, `${role}.log`));
}

test('players that start together all reach their admission', async ({}, info) => {
  const result = {
    schema: 1,
    revision: process.env.GITHUB_SHA ?? null,
    build: process.env.PORTAL_E2E_BURST_BUILD ?? 'not stated',
    host: { cpus: os.cpus().length, model: os.cpus()[0]?.model ?? null, memoryMb: Math.round(os.totalmem() / 1e6), node: process.version },
    target: { ...target, asserted: false, scope: 'Platform part of the path, without Game' },
    budgetReset: 'The admission budget row is deleted before each burst in the disposable database.',
    openFileLimits: {}, phaseSeconds: {}, bursts: [], violations: [],
  };
  const file = info.outputPath('login-burst.json');
  const save = () => writeFileSync(file, JSON.stringify(result, null, 2));

  try {
    for (const budget of budgets) {
      const [mailPort, ...ports] = await freePorts(4);
      const mail = { port: mailPort, username: 'local', password: password() };
      const secret = password();
      // The launcher holds the password of the mail receiver, so it stays out of the uploaded directory.
      const launcherDirectory = mkdtempSync(path.join(os.tmpdir(), 'login-burst-launcher-'));
      const binary = path.join(launcherDirectory, 'portal');
      writeLauncher(binary, budget.setting, mail, ports[2]);
      const steps = [
        { name: 'player', entity: 'account', args: { email: 'burst-template@example.invalid', password: secret, locale: 'en' } },
        { entity: 'oauth-native-client', args: { clientId } },
        { entity: 'world', args: { worldId, name: 'Login burst' } },
        { entity: 'route', args: { worldId, channelId, host: route.host, port: route.port, tlsServerName: route.host, version: 1 } },
      ];
      try {
        await withGatewayHarness({
          steps, worldId, channelId, locale: 'en', origin: `https://localhost:${ports[0]}`, binary, worker: true,
        }, ({ callback, report }) => runStack({ budget, ports, mail, callback, secret, report, result, save }));
      } catch (error) {
        // The other budget still runs, and the numbers so far are kept.
        result.violations.push(`budget ${budget.limit}: ${error.message}`);
      } finally {
        rmSync(launcherDirectory, { recursive: true, force: true });
      }
    }
  } finally {
    save();
    const summary = markdown(result);
    console.log(summary);
    // The workflow uploads this directory only on failure, so the log carries the full result too.
    console.log(`login-burst.json ${JSON.stringify(result)}`);
    if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${summary}\n`);
    await info.attach('login-burst.json', { path: file, contentType: 'application/json' });
  }
  // The limits runner judges its runs itself: refused players are a result there.
  if (limits) return;
  expect(result.violations).toEqual([]);
  expect(result.bursts).toHaveLength(budgets.length * sizes.length * 2);
});
