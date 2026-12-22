// Turns the counters and the bursts of the limits runs into numbers. Measurement branch only.
const round = (value, digits = 1) => Number(value.toFixed(digits));

const subtract = (after, before) => {
  if (typeof after === 'number') return after - (before ?? 0);
  if (typeof after !== 'object' || after === null) return after;
  return Object.fromEntries(Object.entries(after).map(([name, value]) => [name, subtract(value, before?.[name])]));
};

// Settings, and the peak since the start, stay as they are; everything that counts becomes a
// difference and the list of charges keeps only its new entries.
export function counterDelta(before, after) {
  if (!before || !after) return null;
  const { build, hashLimit, connectionLimit, tlsLimit, tlsPeak, charges, ...counted } = after;
  return { build, hashLimit, connectionLimit, tlsLimit, tlsPeak, ...subtract(counted, before), charges: charges.slice(before.charges.length) };
}

// The upper edge of the bucket that holds the rank: at most 19% above the real value.
export function bucketMs(buckets, share) {
  const rows = Object.entries(buckets ?? {}).map(([index, count]) => [Number(index), count]).filter(([, count]) => count > 0).sort((a, b) => a[0] - b[0]);
  const wanted = Math.ceil(share * rows.reduce((sum, [, count]) => sum + count, 0));
  let seen = 0;
  for (const [index, count] of rows) {
    seen += count;
    if (seen >= wanted) return round(2 ** ((index + 1) / 4) / 1000, 2);
  }
  return null;
}

// Microseconds in, milliseconds out; nearest rank.
export function spread(values) {
  if (!values.length) return null;
  const sorted = values.toSorted((a, b) => a - b);
  const rank = share => round(sorted[Math.max(0, Math.ceil(share * sorted.length) - 1)] / 1000, 3);
  return { count: sorted.length, mean: round(sorted.reduce((sum, value) => sum + value, 0) / sorted.length / 1000, 3), p50: rank(0.5), p95: rank(0.95), max: rank(1) };
}

// A charge is [number, time at which it held the row, wait for the row, statement, wait for a connection].
export function budget(charges) {
  const inOrder = charges.toSorted((a, b) => a[1] - b[1]);
  // A charge that already waited when the one before it got the row: the time between the two
  // is how long the row was busy with one charge.
  const turns = inOrder.slice(1).flatMap(([, at, locked], index) => at - locked < inOrder[index][1] ? [at - inOrder[index][1]] : []);
  const span = inOrder.length > 1 ? inOrder.at(-1)[1] - inOrder[0][1] : 0;
  return {
    poolMs: spread(charges.map(charge => charge[4])),
    lockMs: spread(charges.map(charge => charge[2])),
    // From the lock to the answer, so at most this long: the commit and the way back are in it.
    holdMs: spread(charges.map(charge => Math.max(0, charge[3] - charge[2]))),
    turnMs: spread(turns),
    queued: turns.length, charges: charges.length, spanMs: round(span / 1000),
    // Share of the time between the first and the last charge in which others waited for the row.
    busyShare: span ? round(turns.reduce((sum, value) => sum + value, 0) / span, 3) : null,
  };
}

const phase = (row, logins) => ({
  count: row.count,
  meanMs: row.count ? round(row.wallNs / row.count / 1e6, 2) : 0,
  p50Ms: bucketMs(row.buckets, 0.5), p95Ms: bucketMs(row.buckets, 0.95), maxMs: bucketMs(row.buckets, 1),
  wallMsPerLogin: round(row.wallNs / logins / 1e6, 2),
  cpuMsPerLogin: round(row.cpuNs / logins / 1e6, 3),
});

const phases = (rows, logins) => Object.fromEntries(Object.entries(rows ?? {}).filter(([, row]) => row.count > 0).map(([name, row]) => [name, phase(row, logins)]));

export function perLogin(burst, cpus) {
  const logins = Math.max(1, burst.granted);
  const spanSeconds = (burst.wholeMs.max ?? 0) / 1000;
  const serve = burst.counters?.serve;
  return {
    path: burst.path, players: burst.players, granted: burst.granted, refused: burst.refused, failed: burst.failed, retries: burst.retries,
    p50: burst.wholeMs.p50, p95: burst.wholeMs.p95, max: burst.wholeMs.max,
    signInMs: burst.signInMs, requestMs: burst.requestMs, refusals: burst.refusals, violations: burst.violations, heartbeats: burst.heartbeats,
    processes: Object.fromEntries(Object.entries(burst.system.processes).map(([name, row]) => [name, {
      cpuMsPerLogin: round(row.cpuSeconds * 1000 / logins),
      shareOfHost: spanSeconds ? round(row.cpuSeconds / spanSeconds / cpus, 3) : null,
      peakCores: row.peakCores, peakMb: row.peakResidentMb,
    }])),
    saturated: burst.load?.saturated, host: burst.host, database: burst.database,
    settings: serve && { build: serve.build, pool: serve.connectionLimit, slots: serve.tlsLimit },
    tls: serve && { peakSinceStart: serve.tlsPeak, ...serve.counts },
    budget: serve && budget(serve.charges),
    phases: phases(serve?.phases, logins), routes: phases(serve?.routes, logins),
  };
}

const row = cells => `| ${cells.join(' | ')} |`;
const table = (names, rows) => [row(names), row(names.map(() => '---')), ...rows.map(row)].join('\n');
export function median(values) {
  const sorted = values.filter(value => typeof value === 'number' && Number.isFinite(value)).sort((a, b) => a - b);
  if (!sorted.length) return undefined;
  const middle = sorted.length / 2;
  return sorted.length % 2 ? sorted[Math.floor(middle)] : (sorted[middle - 1] + sorted[middle]) / 2;
}

const columns = {
  granted: [burst => burst.granted, 0], refused: [burst => burst.refused, 0], failed: [burst => burst.failed, 0], retries: [burst => burst.retries, 0],
  'p50 ms': [burst => burst.p50, 0], 'p95 ms': [burst => burst.p95, 0], 'max ms': [burst => burst.max, 0],
  'budget: pool p50/p95': [burst => burst.budget?.poolMs?.p50, 1, burst => burst.budget?.poolMs?.p95],
  'row wait p50/p95': [burst => burst.budget?.lockMs?.p50, 2, burst => burst.budget?.lockMs?.p95],
  'row hold p50/p95': [burst => burst.budget?.holdMs?.p50, 2, burst => burst.budget?.holdMs?.p95],
  'row turn p50/p95': [burst => burst.budget?.turnMs?.p50, 2, burst => burst.budget?.turnMs?.p95],
  'pool wait mean': [burst => burst.phases.connection?.meanMs, 1],
  'pool wait/login': [burst => burst.phases.connection?.wallMsPerLogin, 0],
  'TLS dropped': [burst => burst.tls?.tlsDropped, 0], 'TLS peak': [burst => burst.tls?.peakSinceStart, 0],
  'slot held p50/p95': [burst => burst.phases.tlsHeld?.p50Ms, 0, burst => burst.phases.tlsHeld?.p95Ms],
  'CPU/login portal': [burst => burst.processes.serve?.cpuMsPerLogin, 1], 'CPU/login PG': [burst => burst.processes.postgres?.cpuMsPerLogin, 1],
  'host busy': [burst => burst.host?.busyShare, 2],
};

export function markdown(runs) {
  const groups = new Map();
  for (const run of runs.filter(item => !item.warmUp && !item.invalid)) {
    for (const burst of run.bursts) {
      const key = JSON.stringify([burst.path, burst.players, run.name]);
      groups.set(key, [...groups.get(key) ?? [], burst]);
    }
  }
  const order = ['full', 'returning', 'device'];
  const keys = [...groups.keys()].map(key => JSON.parse(key)).sort((a, b) => order.indexOf(a[0]) - order.indexOf(b[0]) || a[1] - b[1] || a[2].localeCompare(b[2]));
  const show = (bursts, [first, digits, second]) => [first, second].filter(Boolean)
    .map(read => median(bursts.map(read))).map(value => value === undefined ? '-' : value.toFixed(digits)).join(' / ');
  return [
    '## Login limits: medians per configuration', '',
    table(['Path', 'Players', 'Configuration', 'Runs', ...Object.keys(columns)], keys.map(key => {
      const bursts = groups.get(JSON.stringify(key));
      return [...key, bursts.length, ...Object.values(columns).map(column => show(bursts, column))];
    })), '',
    'p95 ms of every run', '',
    table(['Path', 'Players', 'Configuration', 'p95 per run', 'p50 per run'], keys.map(key => {
      const bursts = groups.get(JSON.stringify(key));
      return [...key, bursts.map(burst => Math.round(burst.p95 ?? 0)).join(', '), bursts.map(burst => Math.round(burst.p50 ?? 0)).join(', ')];
    })), '',
  ].join('\n');
}
