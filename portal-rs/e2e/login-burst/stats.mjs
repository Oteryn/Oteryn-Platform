// Turns the results of the players into the numbers, the violations and the table of a run.

// Owner's target: this many players at once, this share through in this time, nobody refused.
// The time is for the whole path with Game; this run measures the Platform part only.
export const target = { players: 200, share: 0.95, withinMs: 3000 };

const round = value => Math.round(value * 10) / 10;

// Nearest rank, as in ../perf.
export function distribution(values) {
  if (values.length === 0) return { count: 0 };
  const sorted = values.toSorted((a, b) => a - b);
  const rank = share => round(sorted[Math.ceil(share * sorted.length) - 1]);
  return { count: sorted.length, p50: rank(0.5), p95: rank(0.95), p99: rank(0.99), max: rank(1) };
}

function tally(rows, keys) {
  const counts = new Map();
  for (const row of rows) {
    const key = JSON.stringify(keys.map(name => row[name] ?? null));
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  return [...counts].map(([key, count]) => ({ ...Object.fromEntries(JSON.parse(key).map((value, index) => [keys[index], value])), count }))
    .sort((a, b) => b.count - a.count);
}

// `limit` is the admission budget, `counted` what its row held after the burst and
// `admissions` the stored admissions of the accounts by attempt.
export function summarize({ limit, path, players, results, counted, admissions, preparation = [] }) {
  const of = outcome => results.filter(result => result.outcome === outcome);
  const granted = of('granted');
  const refused = of('refused');
  const failed = of('failed');
  const answers = results.flatMap(result => result.records);
  const whole = granted.map(result => result.wholeMs);
  const steps = [...new Set(answers.map(record => record.step))];
  const handshakes = answers.filter(record => record.handshakeMs !== undefined);
  const last = Math.max(0, ...whole);
  const share = granted.filter(result => result.wholeMs <= target.withinMs).length / players;
  const refusals = tally(answers.filter(record => record.code), ['step', 'status', 'code']);

  const violations = [
    ...tally(preparation, ['step', 'reason']).map(row => `${row.count} sign-ins failed before the burst: ${row.step} ${row.reason}`),
    ...tally(failed, ['step', 'reason']).map(row => `${row.count} players stopped at ${row.step}: ${row.reason}`),
  ];
  if (results.length !== players) violations.push(`${players} players started, ${results.length} reported`);
  const invalid = granted.filter(result => !result.valid).length;
  if (invalid) violations.push(`${invalid} grants are not valid for their player`);
  if (new Set(granted.filter(result => result.valid).map(result => result.digest)).size !== granted.length - invalid) {
    violations.push('two players received the same grant');
  }
  // Every 429 of the gateway has to be the shared budget, which these requests can exhaust or not.
  const gateway = answers.filter(record => record.step === 'gateway');
  const requests = gateway.length;
  if (refused.length && requests <= limit) violations.push(`${refused.length} refusals although ${requests} requests fit the budget of ${limit}`);
  // Each grant takes one request of the budget and each repeated 503 at most one more.
  const unavailable = gateway.filter(record => record.status === 503).length;
  if (refused.length && requests > limit && !failed.length && granted.length + unavailable < Math.min(players, limit)) {
    violations.push(`${granted.length} grants although the budget of ${limit} had room for more`);
  }
  const stored = new Map(admissions.map(row => [row.attempt_ref, row]));
  const unstored = granted.filter(result => !stored.has(result.attemptRef)).length;
  if (unstored) violations.push(`${unstored} grants have no stored admission`);
  // An admission may commit after the gateway gave up with a 503; the budget can then refuse the repeat.
  const strays = refused.filter(result => stored.has(result.attemptRef) &&
    !result.records.some(record => record.step === 'gateway' && record.status === 503)).length;
  if (strays) violations.push(`${strays} refused players have a stored admission`);
  if (new Set(admissions.map(row => row.account_id)).size !== admissions.length) violations.push('an account has two admissions in one burst');

  return {
    budgetPerMinute: limit, path, players,
    granted: granted.length, refused: refused.length, failed: failed.length,
    retries: results.reduce((sum, result) => sum + result.retries, 0),
    refusals, budgetRequestsCounted: counted,
    wholeMs: distribution(whole),
    ...(path === 'full' && { signInMs: distribution(results.map(result => result.signInMs).filter(value => value !== undefined)) }),
    untilRefusedMs: distribution(refused.map(result => result.wholeMs)),
    // Request times exclude the pauses before a repeated request; the whole path includes them.
    requestMs: Object.fromEntries(steps.map(step => [step, distribution(answers.filter(record => record.step === step && record.ms !== undefined).map(record => record.ms))])),
    handshakeMs: distribution(handshakes.map(record => record.handshakeMs)),
    startLagMs: distribution(results.map(result => result.startLagMs)),
    grantsPerSecond: last ? round(granted.length * 1000 / last) : 0,
    shareWithinTarget: Math.round(share * 1000) / 1000,
    // Recorded only. It becomes an assertion when the login work in progress has landed.
    targetMet: share >= target.share && refusals.length === 0 && failed.length === 0,
    violations,
  };
}

const ms = value => value === undefined ? '-' : String(Math.round(value));
const cells = row => `| ${row.join(' | ')} |`;
const table = (names, rows) => [cells(names), cells(names.map(() => '---')), ...rows.map(cells)].join('\n');

export function markdown({ build, host, bursts, violations }) {
  const aimed = bursts.filter(burst => burst.players === target.players);
  const verdict = limit => {
    const rows = aimed.filter(burst => burst.budgetPerMinute === limit);
    return `${limit}/min ${!rows.length ? 'not measured' : rows.every(burst => burst.targetMet) ? 'met' : 'not met'}`;
  };
  return [
    '## Login burst',
    '',
    `Build: ${build}. Host: ${host.cpus} CPUs, ${host.memoryMb} MB, shared by the services, PostgreSQL and the load generator. ` +
      'Platform part only, without Game. Times in ms from the common start, of the granted players only.',
    '',
    table(['Budget/min', 'Path', 'Players', 'Granted', 'Refused', 'Failed', 'p50', 'p95', 'p99', 'Max', 'In 3 s', 'Target', 'Generator'],
      bursts.map(burst => [
        burst.budgetPerMinute, burst.path, burst.players, burst.granted, burst.refused, burst.failed,
        ms(burst.wholeMs.p50), ms(burst.wholeMs.p95), ms(burst.wholeMs.p99), ms(burst.wholeMs.max),
        `${Math.round(burst.shareWithinTarget * 1000) / 10}%`, aimed.includes(burst) ? burst.targetMet ? 'met' : 'not met' : '-', burst.load?.saturated ? 'saturated' : 'ok',
      ])),
    '',
    table(['Budget/min', 'Path', 'Players', 'p95 sign-in', 'p95 characters', 'p95 ticket', 'p95 gateway', 'Portal CPU s', 'Portal peak MB', 'Peak PG connections', 'Peak lock waiters'],
      bursts.map(burst => [
        burst.budgetPerMinute, burst.path, burst.players, ms(burst.signInMs?.p95),
        ...['characters', 'ticket', 'gateway'].map(step => ms(burst.requestMs[step]?.p95)),
        burst.system?.processes.serve?.cpuSeconds ?? '-', burst.system?.processes.serve?.peakResidentMb ?? '-',
        burst.database?.peak.connections ?? '-', burst.database?.peak.lockWaiters ?? '-',
      ])),
    '',
    `Target (${target.players} at once, ${target.share * 100}% within ${target.withinMs / 1000} s, no refusals) by budget: ` +
      `${[...new Set(bursts.map(burst => burst.budgetPerMinute))].map(verdict).join(', ')}. Recorded, not asserted yet.`,
    '',
    ...violations.map(text => `- FAILED: ${text}`),
    '',
  ].join('\n');
}
