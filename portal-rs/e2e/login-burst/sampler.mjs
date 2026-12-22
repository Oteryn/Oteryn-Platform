// Samples the processes through /proc and PostgreSQL through its statistics views.
import { readdirSync, readFileSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';

const processGapMs = 200;
const databaseGapMs = 100;
// Linux reports CPU time in ticks of 10 ms and resident memory in pages of 4 KiB.
const tickSeconds = 0.01;
const pageMb = 4096 / 1e6;
const round = (value, digits = 1) => Number(value.toFixed(digits));

function read(file) {
  try {
    return readFileSync(file, 'utf8');
  } catch {
    return undefined;
  }
}

export function parseStat(text) {
  // The command name may contain spaces, so the fields start after its closing bracket.
  const fields = text.slice(text.lastIndexOf(')') + 2).split(' ');
  return { ticks: Number(fields[11]) + Number(fields[12]), threads: Number(fields[17]), pages: Number(fields[21]) };
}

const postgres = () => readdirSync('/proc').filter(entry => /^\d+$/.test(entry) && read(`/proc/${entry}/comm`)?.trim() === 'postgres').map(Number);
const memoryAvailableMb = () => Number(/^MemAvailable:\s+(\d+) kB/m.exec(read('/proc/meminfo') ?? '')?.[1] ?? NaN) / 1000;

export const running = pid => read(`/proc/${pid}/stat`) !== undefined;
export const openFileLimit = pid => {
  const value = /^Max open files\s+(\S+)/m.exec(read(`/proc/${pid}/limits`) ?? '')?.[1];
  return value === 'unlimited' ? Infinity : Number(value);
};

// The services are direct children of the harness and carry their role as the first argument.
export function servicePids(harness) {
  const children = read(`/proc/${harness}/task/${harness}/children`)?.trim().split(/\s+/).map(Number) ?? [];
  return Object.fromEntries(children.map(pid => [read(`/proc/${pid}/cmdline`)?.split('\0')[1], pid])
    .filter(([role]) => ['serve', 'worker', 'gateway'].includes(role)));
}

export function sampleProcesses(groups) {
  const totals = {};
  const started = performance.now();
  let lowestMemory = Infinity;
  function sample() {
    const at = performance.now();
    // CPU time comes in whole ticks: the short gap before the last sample would read as a false peak.
    const long = total => total.at !== undefined && at - total.at >= processGapMs / 2;
    lowestMemory = Math.min(lowestMemory, memoryAvailableMb());
    for (const [name, pids] of Object.entries({ ...groups, postgres: postgres() })) {
      const total = totals[name] ??= { seen: new Map(), seconds: 0, peakCores: 0, peakProcessCores: 0, peakMb: 0, peakThreads: 0, processes: 0 };
      const rows = pids.map(pid => [pid, read(`/proc/${pid}/stat`)]).filter(([, text]) => text).map(([pid, text]) => [pid, parseStat(text)]);
      let ticks = 0;
      for (const [pid, row] of rows) {
        // A process that started during the burst counts from its first tick.
        const before = total.seen.get(pid) ?? (total.at === undefined ? row.ticks : 0);
        const used = row.ticks - before;
        ticks += used;
        if (long(total)) total.peakProcessCores = Math.max(total.peakProcessCores, used * tickSeconds * 1000 / (at - total.at));
        total.seen.set(pid, row.ticks);
      }
      total.seconds += ticks * tickSeconds;
      if (long(total)) total.peakCores = Math.max(total.peakCores, ticks * tickSeconds * 1000 / (at - total.at));
      total.at = at;
      total.peakMb = Math.max(total.peakMb, rows.reduce((sum, [, row]) => sum + row.pages * pageMb, 0));
      total.peakThreads = Math.max(total.peakThreads, rows.reduce((sum, [, row]) => sum + row.threads, 0));
      total.processes = Math.max(total.processes, rows.length);
    }
  }
  sample();
  const timer = setInterval(sample, processGapMs);
  return () => {
    clearInterval(timer);
    sample();
    const elapsed = (performance.now() - started) / 1000;
    return {
      lowestAvailableMemoryMb: round(lowestMemory, 0),
      processes: Object.fromEntries(Object.entries(totals).map(([name, total]) => [name, {
        processes: total.processes, cpuSeconds: round(total.seconds, 2), averageCores: round(total.seconds / elapsed, 2),
        peakCores: round(total.peakCores, 2), peakProcessCores: round(total.peakProcessCores, 2), peakResidentMb: round(total.peakMb), peakThreads: total.peakThreads,
      }])),
    };
  };
}

// Connections by state, sessions that wait for a lock and the longest such wait. No query text is read.
const connectionsSql = `SELECT
  count(*)::int AS connections,
  (count(*) FILTER (WHERE state = 'active'))::int AS active,
  (count(*) FILTER (WHERE state LIKE 'idle in transaction%'))::int AS idle_in_transaction,
  (count(*) FILTER (WHERE wait_event_type = 'Lock'))::int AS lock_waiters,
  COALESCE((SELECT max(EXTRACT(epoch FROM clock_timestamp() - waitstart)) FROM pg_locks WHERE NOT granted), 0)::float8 AS lock_wait_seconds,
  COALESCE(array_agg(wait_event_type || ':' || wait_event) FILTER (WHERE state = 'active' AND wait_event IS NOT NULL), '{}') AS waits
  FROM pg_stat_activity WHERE datname = current_database() AND application_name <> $1 AND backend_type = 'client backend'`;

// The connections of this test carry this name and stay out of the numbers.
export const ownConnections = 'login-burst';

export function sampleDatabase(client) {
  const peak = { connections: 0, active: 0, idleInTransaction: 0, lockWaiters: 0, longestLockWaitMs: 0 };
  const waits = new Map();
  let samples = 0;
  let samplesWithLockWait = 0;
  let failed = 0;
  let stopped = false;
  const done = (async () => {
    while (!stopped) {
      try {
        const { rows: [row] } = await client.query(connectionsSql, [ownConnections]);
        samples += 1;
        samplesWithLockWait += row.lock_waiters > 0 ? 1 : 0;
        peak.connections = Math.max(peak.connections, row.connections);
        peak.active = Math.max(peak.active, row.active);
        peak.idleInTransaction = Math.max(peak.idleInTransaction, row.idle_in_transaction);
        peak.lockWaiters = Math.max(peak.lockWaiters, row.lock_waiters);
        peak.longestLockWaitMs = Math.max(peak.longestLockWaitMs, Math.round(row.lock_wait_seconds * 1000));
        for (const wait of row.waits) waits.set(wait, (waits.get(wait) ?? 0) + 1);
      } catch {
        failed += 1;
      }
      await delay(databaseGapMs);
    }
  })();
  return async () => {
    stopped = true;
    await done;
    const common = [...waits].sort((a, b) => b[1] - a[1]).slice(0, 8);
    return { samples, failedSamples: failed, samplesWithLockWait, peak, waitEvents: Object.fromEntries(common) };
  };
}
