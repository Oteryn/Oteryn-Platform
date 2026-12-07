import { spawn } from 'node:child_process';
import { readFile, writeFile, mkdir } from 'node:fs/promises';
import { arch, cpus, platform } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { budgets, evaluate } from './evaluate.mjs';
import { fixtureOrigin, measureHttp } from './http.mjs';

const publicRoutes = [
  { name: 'home-en', path: '/en', status: 200 },
  { name: 'home-pl', path: '/pl', status: 200 },
  { name: 'worlds-en', path: '/en/worlds', status: 200 },
];
const toolsRoutes = [
  {
    name: 'calculator-loot-en', path: '/en/wiki/calculators?calculator=loot&total=10&members=3',
    status: 200, contains: '<output>3; 1</output>',
  },
];

export function validate(config) {
  if (config.atlasWiring !== undefined && typeof config.atlasWiring !== 'boolean') {
    throw new Error('atlasWiring must be a boolean');
  }
  for (const [key, minimum] of Object.entries({
    httpSamplesPerRoute: 100, coldTrials: 3, frames: 100, buildTrials: 3,
  })) {
    if (!Number.isSafeInteger(config[key]) || config[key] < minimum) {
      throw new Error(`${key} must be an integer >= ${minimum}`);
    }
  }
  for (const key of ['publicRps', 'toolsRps', 'expectedInternalRps', 'gatewayRps']) {
    if (!Number.isFinite(config[key]) || config[key] <= 0) throw new Error(`${key} must be positive`);
  }
  for (const key of ['fixtureRevision', 'referenceMachine', 'goRevision', 'contentChange']) {
    if (!/^[\w .:/+-]{1,160}$/.test(config[key] ?? '')) {
      throw new Error(`Supply a non-sensitive ${key} label`);
    }
  }
  for (const key of ['prepare', 'measure']) {
    const command = config.build?.[key];
    if (!Array.isArray(command) || !command.length || command.some((arg) => typeof arg !== 'string')) {
      throw new Error(`build.${key} must be an executable and arguments`);
    }
  }
  if (!config.internal?.target?.certFile || !config.internal.target.keyFile ||
      !config.internal.routes?.length ||
      !config.internal.routes.every((route) => route.path.startsWith('/internal/v1/') &&
        route.status >= 200 && route.status < 300 && route.contains)) {
    throw new Error('Supply successful /internal/v1 routes with mTLS and response markers');
  }
  if (!config.gateway?.goTarget || !config.gateway.target ||
      fixtureOrigin(config.gateway.goTarget.origin).origin === fixtureOrigin(config.gateway.target.origin).origin ||
      !config.gateway.routes?.length || !config.gateway.routes.every((route) =>
        route.path === '/v1/login' && route.method === 'POST' && route.bodiesFile &&
        route.status >= 200 && route.status < 300 && route.contains)) {
    throw new Error('Supply successful matched gateway login fixtures with per-request bodies and response markers');
  }
}

async function runBuild([command, ...args], cwd, trial, phase) {
  const started = performance.now();
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      cwd, env: { ...process.env, PORTAL_PERF_BUILD_TRIAL: String(trial) }, stdio: 'ignore',
      timeout: 60 * 60 * 1000, killSignal: 'SIGKILL',
    });
    child.once('error', () => reject(new Error(`Build ${phase} could not start on trial ${trial}`)));
    child.once('exit', (code, signal) => {
      if (code === 0) resolve(performance.now() - started);
      else reject(new Error(`Build ${phase} failed on trial ${trial} (${signal ?? code})`));
    });
  });
}

function markdown(report) {
  const ms = (value) => value === undefined ? '—' : value.toFixed(3);
  return [
    report.atlasWiring ? '# Portal performance wiring' : '# Portal launch performance',
    '',
    report.source,
    '',
    `Run ${report.startedAt} · **${report.passed ? 'PASS' : 'FAIL'}**`,
    '',
    `Fixture ${report.fixtureRevision} · Go baseline ${report.goRevision} · Reference machine ${report.referenceMachine}`,
    `Content change ${report.contentChange} · Internal load ${report.workload.internalRps} requests/s`,
    '',
    '| Metric | Fixture | Samples | p95 ms | p99 ms | Max ms | Gate (ms) | Result |',
    '| --- | --- | ---: | ---: | ---: | ---: | --- | --- |',
    ...report.results.map(({ metric, fixture, observed = {}, operator, limitMs, statistic, passed, baseline }) =>
      `| ${metric} | ${fixture} | ${observed.count ?? 0} | ${ms(observed.p95)} | ${ms(observed.p99)} | ${ms(observed.max)} | ${statistic ?? '—'} ${operator ?? ''} ${ms(limitMs)}${baseline ? ' (Go)' : ''} | ${passed ? 'PASS' : 'FAIL'} |`),
    '',
    ...report.results.filter(({ error }) => error).map(({ metric, fixture, error }) =>
      `- ${metric}/${fixture} — ${error}`),
    '',
  ].join('\n');
}

export function recordAtlas(record, atlas, wiring) {
  record('atlas-first-frame', 'overview-en', atlas.firstFrames);
  record('atlas-cpu-frame', wiring ? 'wiring-pan-en' : 'pan-en', atlas.cpuFrames, undefined, atlas.panError);
}

async function main() {
  const [configFile, outputDirectory] = process.argv.slice(2);
  if (!configFile || !outputDirectory || process.argv.length !== 4) {
    throw new Error('Usage: node run.mjs <fixture-run.json> <new-output-directory>');
  }
  let config;
  try {
    config = JSON.parse(await readFile(configFile, 'utf8'));
  } catch {
    throw new Error('Could not read fixture run JSON');
  }
  validate(config);
  await mkdir(outputDirectory);
  const internalRps = budgets.internalLoadMultiplier * config.expectedInternalRps;
  const report = {
    source: budgets.source, startedAt: new Date().toISOString(),
    fixtureRevision: config.fixtureRevision, goRevision: config.goRevision, contentChange: config.contentChange,
    referenceMachine: config.referenceMachine,
    runner: { cpu: cpus()[0]?.model, logicalCpus: cpus().length, arch: arch(), os: platform(), node: process.version },
    workload: {
      httpSamplesPerRoute: config.httpSamplesPerRoute, coldTrials: config.coldTrials,
      frames: config.frames, buildTrials: config.buildTrials,
      publicRps: config.publicRps, toolsRps: config.toolsRps, gatewayRps: config.gatewayRps,
      expectedInternalRps: config.expectedInternalRps, internalRps,
      atlasDownloadBitsPerSecond: budgets.atlasDownloadBitsPerSecond,
    },
    atlasWiring: config.atlasWiring === true,
    results: [],
  };
  function record(metric, fixture, samples, baseline, error) {
    report.results.push({
      metric, fixture,
      ...(error ? { passed: false, error } : evaluate(metric, samples, baseline)),
    });
  }

  async function httpGroup(metric, target, routes, rps, baselineTarget) {
    try {
      const result = await measureHttp(target, routes, rps, config.httpSamplesPerRoute);
      const go = baselineTarget && await measureHttp(baselineTarget, routes, rps, config.httpSamplesPerRoute);
      for (const { name } of routes) {
        const currentError = result.scheduleError ?? result.errors[name];
        const goError = go?.scheduleError ?? go?.errors[name];
        const error = currentError ?? (goError && `Go baseline: ${goError}`);
        const complete = result.samples[name].length === config.httpSamplesPerRoute &&
          (!go || go.samples[name].length === config.httpSamplesPerRoute);
        record(metric, name, result.samples[name], go?.samples[name], error ||
          (!complete ? 'Incomplete sample set' : undefined));
      }
    } catch {
      record(metric, 'workload', [], undefined, 'Could not prepare or measure HTTP fixture workload');
    }
  }

  await httpGroup('public', config.public, publicRoutes, config.publicRps);
  await httpGroup('tools', config.public, toolsRoutes, config.toolsRps);
  await httpGroup('internal', config.internal.target, config.internal.routes, internalRps);
  await httpGroup('gateway', config.gateway.target, config.gateway.routes, config.gatewayRps, config.gateway.goTarget);

  try {
    const { measureAtlas } = await import('./atlas.mjs');
    const atlas = await measureAtlas(config.public, config);
    report.runner.chromium = atlas.chromium;
    recordAtlas(record, atlas, config.atlasWiring);
  } catch {
    for (const metric of ['atlas-first-frame', 'atlas-cpu-frame']) {
      record(metric, 'atlas-en', [], undefined, 'Atlas fixture, browser, or frame measurement failed');
    }
  }

  try {
    const builds = [];
    for (let trial = 1; trial <= config.buildTrials; trial++) {
      await runBuild(config.build.prepare, config.build.cwd, trial, 'preparation');
      builds.push(await runBuild(config.build.measure, config.build.cwd, trial, 'measurement'));
    }
    record('incremental-content-build', 'content-change', builds);
  } catch (error) {
    const message = error.message.startsWith('Build ') ? error.message : 'Could not measure the content build';
    record('incremental-content-build', 'content-change', [], undefined, message);
  }

  report.passed = report.results.every(({ passed }) => passed);
  await writeFile(join(outputDirectory, 'report.json'), JSON.stringify(report, null, 2) + '\n');
  await writeFile(join(outputDirectory, 'report.md'), markdown(report));
  console.log(`Portal ${report.atlasWiring ? 'performance wiring' : 'launch performance'} ${report.passed ? 'PASS' : 'FAIL'}`);
  process.exitCode = report.passed ? 0 : 1;
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  main().catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
